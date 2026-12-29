use super::{Process, ProcessState, lock};
use cassql_core::{CasError, CasResult};
use std::ffi::{c_int, c_void};
use std::io;
use std::sync::Arc;
use std::time::Duration;

const ACTIVE: Duration = Duration::from_millis(5);
const IDLE: Duration = Duration::from_millis(100);
// Folga para GC e pool de threads do .NET; o limite vale por auxiliar.
const THREADS: i32 = 128;
const RUSAGE_INFO_V0: c_int = 0;
const PROC_PIDTASKINFO: c_int = 4;

#[repr(C)]
#[derive(Default)]
struct RusageInfo {
    prefix: [u64; 9],
    phys_footprint: u64,
    times: [u64; 2],
}

#[repr(C)]
#[derive(Default)]
struct TaskInfo {
    sizes_and_times: [u64; 6],
    counters: [i32; 9],
    thread_count: i32,
    running: i32,
    priority: i32,
}

#[link(name = "proc")]
unsafe extern "C" {
    fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, size: c_int) -> c_int;
}

impl Process {
    pub(in super::super) fn set_idle(&self, idle: bool) {
        lock(&self.state).idle = idle;
        self.changed.notify_one();
    }

    pub(super) fn start_monitor(self: &Arc<Self>, memory: u64) -> CasResult<()> {
        let running = sample(&mut lock(&self.state), memory);
        self.check_violation()?;
        if running {
            let process = Arc::downgrade(self);
            std::thread::Builder::new().name("cassql-clr-monitor".into()).spawn(move || {
                while let Some(process) = process.upgrade() {
                    let mut state = lock(&process.state);
                    if !sample(&mut state, memory) { break; }
                    let interval = if state.idle { IDLE } else { ACTIVE };
                    drop(process.changed.wait_timeout(state, interval).unwrap_or_else(std::sync::PoisonError::into_inner));
                }
            })?;
        }
        Ok(())
    }

    pub(super) fn check_violation(&self) -> CasResult<()> {
        if let Some((number, message)) = &lock(&self.state).violation {
            return Err(CasError::Sql { number: *number, message: message.clone() });
        }
        Ok(())
    }
}

fn sample(state: &mut ProcessState, memory: u64) -> bool {
    let Some(child) = state.child.as_mut() else { return false; };
    // Com a trava, só este Child pode recolher o PID. Um filho não recolhido não tem PID reutilizável.
    if matches!(child.try_wait(), Ok(Some(_))) { return false; }
    let violation = match usage(child.id() as c_int) {
        Ok((bytes, _)) if bytes > memory => Some((6532, format!(
            "O auxiliar CLR ultrapassou a memória vigiada no macOS ({bytes} bytes, limiar {memory} bytes)."))),
        Ok((_, threads)) if threads > THREADS => Some((6522, format!(
            "O auxiliar CLR ultrapassou o limite de threads no macOS ({threads}, limite {THREADS})."))),
        Ok(_) => None,
        Err(_) if matches!(child.try_wait(), Ok(Some(_))) => return false,
        Err(error) => Some((6522, format!("Falha na vigilância de recursos do auxiliar CLR no macOS: {error}"))),
    };
    let Some(violation) = violation else { return true; };
    state.violation = Some(violation);
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn usage(pid: c_int) -> io::Result<(u64, i32)> {
    let mut memory = RusageInfo::default();
    let mut task = TaskInfo::default();
    let size = std::mem::size_of::<TaskInfo>() as c_int;
    // SAFETY: estruturas repr(C) e tamanhos de rusage_info_v0 e proc_taskinfo do SDK Darwin.
    unsafe {
        if proc_pid_rusage(pid, RUSAGE_INFO_V0, (&raw mut memory).cast()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let read = proc_pidinfo(pid, PROC_PIDTASKINFO, 0, (&raw mut task).cast(), size);
        if read == 0 { return Err(io::Error::last_os_error()); }
        if read != size {
            return Err(io::Error::other("Amostra de threads do macOS inválida."));
        }
    }
    Ok((memory.phys_footprint, task.thread_count))
}
