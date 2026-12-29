use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile};
use windows_sys::Win32::Security::{FreeSid, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::*;

pub(super) struct Child { process: OwnedHandle, job: OwnedHandle, _desktop: Option<Desktop> }
impl Child {
    pub fn kill(&mut self) -> io::Result<()> { check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) }) }
    pub fn wait(&mut self) -> io::Result<ExitStatus> { self.status(INFINITE)?.ok_or(io::ErrorKind::Other.into()) }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> { self.status(0) }
    pub fn wait_for_exit(&mut self) -> io::Result<Option<ExitStatus>> { self.status(1000) }
    fn status(&self, delay: u32) -> io::Result<Option<ExitStatus>> {
        unsafe {
            match WaitForSingleObject(self.process.as_raw_handle(), delay) {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))?;
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                WAIT_TIMEOUT => Ok(None),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
}

fn check(ok: i32) -> io::Result<()> { if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) } }
fn wide(s: &OsStr) -> Vec<u16> { s.encode_wide().chain([0]).collect() }
fn handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) }
    else { Ok(unsafe { OwnedHandle::from_raw_handle(raw) }) }
}

struct Sid(PSID);
impl Drop for Sid { fn drop(&mut self) { if !self.0.is_null() { unsafe { FreeSid(self.0); } } } }

/// Perfil do AppContainer: só precisa existir até o processo ser criado.
struct Profile<'a>(&'a [u16]);
impl Drop for Profile<'_> {
    fn drop(&mut self) {
        let result = unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
        if result < 0 { tracing::warn!("falha ao apagar o perfil AppContainer do CLR: {result:#x}"); }
    }
}

struct Local(*mut c_void);
impl Drop for Local { fn drop(&mut self) { unsafe { LocalFree(self.0); } } }

struct Desktop { station: HWINSTA, desktop: HDESK }
// SAFETY: os handles pertencem ao processo, e o auxiliar não os herda.
unsafe impl Send for Desktop {}
impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe {
            if !self.desktop.is_null() { CloseDesktop(self.desktop); }
            CloseWindowStation(self.station);
        }
    }
}

impl Desktop {
    fn create(name: &[u16], sid: PSID) -> io::Result<Self> {
        static STATION: Mutex<()> = Mutex::new(());
        const CWF_CREATE_ONLY: u32 = 1;
        let mut sid_text = null_mut();
        check(unsafe { ConvertSidToStringSidW(sid, &mut sid_text) })?;
        let sid_owner = Local(sid_text.cast());
        let sid_len = unsafe { (0..).take_while(|&i| *sid_text.add(i) != 0).count() };
        let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid_text, sid_len) });
        drop(sid_owner);
        let security_descriptor = |rights: &str| -> io::Result<Local> {
            let mut descriptor = Local(null_mut());
            let sddl = wide(OsStr::new(&format!("D:P(A;;GA;;;SY)(A;;{rights};;;{sid})S:(ML;;NW;;;LW)")));
            check(unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor.0, null_mut()) })?;
            Ok(descriptor)
        };
        // USER32 exige acesso ao desktop para iniciar o CoreCLR na sessão 0.
        // O SID só recebe acesso à sua estação privada; as restrições do job continuam valendo.
        let station_descriptor = security_descriptor("GRGX")?;
        let desktop_rights = DESKTOP_READ_CONTROL | DESKTOP_ENUMERATE | DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_WRITEOBJECTS;
        let desktop_descriptor = security_descriptor(&format!("{desktop_rights:#x}"))?;
        let mut security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: station_descriptor.0, bInheritHandle: 0 };
        let _lock = super::lock(&STATION);
        let previous = unsafe { GetProcessWindowStation() };
        if previous.is_null() { return Err(io::Error::last_os_error()); }
        let station = unsafe { CreateWindowStationW(name.as_ptr(), CWF_CREATE_ONLY, GENERIC_ALL, &security) };
        if station.is_null() { return Err(io::Error::last_os_error()); }
        let mut private = Self { station, desktop: null_mut() };
        check(unsafe { SetProcessWindowStation(station) })?;
        let desktop = wide(OsStr::new("Default"));
        security.lpSecurityDescriptor = desktop_descriptor.0;
        private.desktop = unsafe { CreateDesktopW(desktop.as_ptr(), null(), null(), 0, DESKTOP_CREATEWINDOW, &security) };
        let desktop_error = private.desktop.is_null().then(io::Error::last_os_error);
        check(unsafe { SetProcessWindowStation(previous) })?;
        if let Some(error) = desktop_error { return Err(error); }
        Ok(private)
    }
}

struct Attributes(Vec<usize>);
impl Attributes {
    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST { self.0.as_mut_ptr().cast() }
    fn new() -> io::Result<Self> {
        let mut size = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size); }
        if size == 0 { return Err(io::Error::last_os_error()); }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        check(unsafe { InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 3, 0, &mut size) })?;
        Ok(Self(storage))
    }
    fn add<T>(&mut self, attribute: u32, value: &T) -> io::Result<()> {
        check(unsafe { UpdateProcThreadAttribute(self.pointer(), 0, attribute as usize, (value as *const T).cast(), size_of::<T>(), null_mut(), null()) })
    }
}
impl Drop for Attributes { fn drop(&mut self) { unsafe { DeleteProcThreadAttributeList(self.pointer()); } } }

fn pipe(inherit_read: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    let attr = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
    check(unsafe { CreatePipe(&mut read, &mut write, &attr, 0) })?;
    let (read, write) = (handle(read)?, handle(write)?);
    let parent = if inherit_read { &write } else { &read };
    check(unsafe { SetHandleInformation(parent.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) })?;
    Ok((read, write))
}

fn quote(argument: &OsStr, line: &mut Vec<u16>) {
    let (quote, slash) = (b'"' as u16, b'\\' as u16);
    line.push(quote);
    let mut slashes = 0;
    for ch in argument.encode_wide() {
        if ch == slash { slashes += 1; continue; }
        line.extend(std::iter::repeat_n(slash, if ch == quote { slashes * 2 + 1 } else { slashes }));
        line.push(ch);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(slash, slashes * 2));
    line.extend([quote, b' ' as u16]);
}

pub(super) fn spawn(dotnet: &Path, helper: &Path, data: &Path, logs: &Path, memory: u64, heap: &str) -> io::Result<(Child, File, File, std::net::TcpListener)> {
    cassql_core::private_fs::protect_from_appcontainers(data)?;
    if logs != data { cassql_core::private_fs::protect_from_appcontainers(logs)?; }

    let profile_name = format!("casSQL.CLR.{}", cassql_core::SessionId::new().0.simple());
    let name = wide(OsStr::new(&profile_name));
    let mut sid = Sid(null_mut());
    let result = unsafe { CreateAppContainerProfile(name.as_ptr(), name.as_ptr(), name.as_ptr(), null(), 0, &mut sid.0) };
    if result < 0 { return Err(io::Error::from_raw_os_error(result)); }
    let profile = Profile(&name);
    let capabilities = SECURITY_CAPABILITIES { AppContainerSid: sid.0, Capabilities: null_mut(), CapabilityCount: 0, Reserved: 0 };
    let job = handle(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = usize::try_from(memory).map_err(|_| io::ErrorKind::InvalidInput)?;
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS { UIRestrictionsClass: 0xff };
    unsafe {
        check(SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation, (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size_of_val(&limits) as u32))?;
        check(SetInformationJobObject(job.as_raw_handle(), JobObjectBasicUIRestrictions, (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(), size_of_val(&ui) as u32))?;
    }
    let (child_in, parent_out) = pipe(true)?;
    let (parent_in, child_out) = pipe(false)?;
    let (error_read, child_error) = pipe(false)?;
    let inherit = [child_in.as_raw_handle(), child_out.as_raw_handle(), child_error.as_raw_handle()];
    let jobs = [job.as_raw_handle()];
    let mut attributes = Attributes::new()?;
    attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherit)?;
    attributes.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
    attributes.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;

    let pid = std::process::id().to_string();
    let mut session = 0;
    check(unsafe { ProcessIdToSessionId(std::process::id(), &mut session) })?;
    let mut desktop_name = wide(OsStr::new(&format!("{profile_name}\\Default")));
    let desktop = if session == 0 { Some(Desktop::create(&name, sid.0)?) } else { None };
    let memory = memory.to_string();
    let probe = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let port = probe.local_addr()?.port().to_string();
    let mut command = Vec::new();
    for arg in [dotnet.as_os_str(), helper.as_os_str(), OsStr::new("windows"), dotnet.as_os_str(), helper.as_os_str(), OsStr::new(&pid),
        data.as_os_str(), logs.as_os_str(), OsStr::new(&memory), OsStr::new(&port)] { quote(arg, &mut command); }
    command.push(0);
    let system_root = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
    let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or(io::ErrorKind::NotFound)?;
    let mut env = wide(OsStr::new("DOTNET_EnableDiagnostics=0"));
    env.extend(wide(OsStr::new(&format!("DOTNET_GCHeapHardLimit={heap}"))));
    env.extend(OsStr::new("LOCALAPPDATA=").encode_wide());
    env.extend(wide(&local_app_data));
    env.extend(OsStr::new("SystemRoot=").encode_wide());
    env.extend(wide(&system_root));
    env.push(0);
    let cwd = wide(helper.parent().ok_or(io::ErrorKind::InvalidInput)?.as_os_str());
    let executable = wide(dotnet.as_os_str());
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    if desktop.is_some() { startup.StartupInfo.lpDesktop = desktop_name.as_mut_ptr(); }
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherit[0];
    startup.StartupInfo.hStdOutput = inherit[1];
    startup.StartupInfo.hStdError = inherit[2];
    startup.lpAttributeList = attributes.pointer();
    let mut process = PROCESS_INFORMATION::default();
    let created = unsafe {
        check(CreateProcessW(executable.as_ptr(), command.as_mut_ptr(), null(), null(), 1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            env.as_ptr().cast::<c_void>(), cwd.as_ptr(), &startup.StartupInfo, &mut process))
    };
    drop(profile);
    created?;
    let process_handle = handle(process.hProcess)?;
    let _thread = handle(process.hThread)?;
    drop(error_read);
    Ok((Child { process: process_handle, job, _desktop: desktop }, File::from(parent_out), File::from(parent_in), probe))
}
