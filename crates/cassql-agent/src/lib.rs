use cassql_core::error_log::{Level, AGENT};
use cassql_core::{CasError, CasResult, det};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Timelike, Utc,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

const AGENT_FILE_NAME: &str = "msdb_agent.json";
const MAX_STEP_TRANSITIONS: usize = 256;

/// Action to take after a job step succeeds or fails (matches SQL Server Agent msdb step actions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepAction {
    QuitWithSuccess,
    QuitWithFailure,
    GoToNextStep,
    GoToStep(u32),
}

/// A single executable step inside a SQL Agent job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStep {
    pub step_id: u32,
    pub step_name: String,
    #[serde(default = "default_subsystem")]
    pub subsystem: String,
    pub command: String,
    #[serde(default = "default_database")]
    pub database: String,
    #[serde(default)]
    pub retry_attempts: u32,
    #[serde(default)]
    pub retry_interval_secs: u64,
    #[serde(default = "default_on_success")]
    pub on_success: StepAction,
    #[serde(default = "default_on_fail")]
    pub on_fail: StepAction,
    // W8: extra msdb.dbo.sysjobsteps columns kept only for round-trip through sp_help_jobstep / sysjobsteps.
    #[serde(default)]
    pub flags: i32,
    #[serde(default)]
    pub cmdexec_success_code: i32,
    #[serde(default)]
    pub os_run_priority: i32,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub database_user_name: Option<String>,
    #[serde(default)]
    pub output_file_name: Option<String>,
    #[serde(default)]
    pub additional_parameters: Option<String>,
}

fn default_subsystem() -> String {
    "TSQL".to_string()
}

fn default_database() -> String {
    "master".to_string()
}

fn default_on_success() -> StepAction {
    StepAction::GoToNextStep
}

fn default_on_fail() -> StepAction {
    StepAction::QuitWithFailure
}

impl JobStep {
    pub fn new(
        step_id: u32,
        step_name: impl Into<String>,
        database: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        Self {
            step_id,
            step_name: step_name.into(),
            subsystem: default_subsystem(),
            command: command.into(),
            database: database.into(),
            retry_attempts: 0,
            retry_interval_secs: 0,
            on_success: StepAction::GoToNextStep,
            on_fail: StepAction::QuitWithFailure,
            flags: 0,
            cmdexec_success_code: 0,
            os_run_priority: 0,
            server: None,
            database_user_name: None,
            output_file_name: None,
            additional_parameters: None,
        }
    }
}

/// Schedule recurrence definition for a job schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScheduleKind {
    /// Run repeatedly every `interval_secs` seconds.
    Interval { interval_secs: u64 },
    /// Run once daily at the given UTC wall-clock time (`hour`: 0..23, `minute`: 0..59, `second`: 0..59).
    Daily { hour: u8, minute: u8, second: u8 },
    /// Run a single time at `run_at` and disable afterwards.
    Once { run_at: DateTime<Utc> },
    /// W8: recurrence described by `JobSchedule::spec` (msdb `sp_add_schedule` freq_* columns, local time).
    Spec,
    /// Agenda de cluster: calendário UTC, sem rearmar no startup.
    SpecUtc,
}

/// W8: raw `sp_add_schedule` frequency columns (what `sysschedules` shows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSpec {
    pub freq_type: i32,
    pub freq_interval: i32,
    pub freq_subday_type: i32,
    pub freq_subday_interval: i32,
    pub freq_relative_interval: i32,
    pub freq_recurrence_factor: i32,
    pub active_start_date: i32,
    pub active_end_date: i32,
    pub active_start_time: i32,
    pub active_end_time: i32,
}

impl Default for ScheduleSpec {
    fn default() -> Self {
        Self {
            freq_type: 0,
            freq_interval: 0,
            freq_subday_type: 0,
            freq_subday_interval: 0,
            freq_relative_interval: 0,
            freq_recurrence_factor: 0,
            active_start_date: 0,
            active_end_date: 99991231,
            active_start_time: 0,
            active_end_time: 235959,
        }
    }
}

fn hms_to_secs(v: i32) -> i64 {
    let v = v.clamp(0, 235959) as i64;
    (v / 10000) * 3600 + ((v / 100) % 100) * 60 + v % 100
}

fn ymd_to_date(v: i32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(v / 10000, ((v / 100) % 100) as u32, (v % 100) as u32)
}

impl ScheduleSpec {
    /// First wall-clock instant strictly after `after` matching this recurrence (None = never again).
    /// ponytail: freq_type 32 (monthly relative), 64 (agent start) and 128 (idle) are stored but never fire.
    pub fn next_after(&self, created: NaiveDate, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let start = ymd_to_date(self.active_start_date).unwrap_or(created);
        let end = ymd_to_date(self.active_end_date).unwrap_or(NaiveDate::MAX);
        let start_secs = hms_to_secs(self.active_start_time);
        let end_secs = hms_to_secs(self.active_end_time);
        let step = match self.freq_subday_type {
            2 => self.freq_subday_interval as i64,
            4 => self.freq_subday_interval as i64 * 60,
            8 => self.freq_subday_interval as i64 * 3600,
            _ => 0,
        };
        let mut day = after.date().max(start);
        for _ in 0..4000 {
            if day > end {
                return None;
            }
            if self.day_matches(day, start) {
                let after_secs = if day == after.date() {
                    after.time().num_seconds_from_midnight() as i64
                } else {
                    -1
                };
                let cand = if self.freq_type == 1 || step <= 0 {
                    (start_secs > after_secs).then_some(start_secs)
                } else if after_secs < start_secs {
                    Some(start_secs)
                } else {
                    let n = (after_secs - start_secs) / step + 1;
                    Some(start_secs + n * step)
                };
                if let Some(s) = cand {
                    if s <= end_secs.max(start_secs) && s < 86400 {
                        return day.and_hms_opt((s / 3600) as u32, ((s / 60) % 60) as u32, (s % 60) as u32);
                    }
                }
            }
            if self.freq_type == 1 {
                return None;
            }
            day = day.succ_opt()?;
        }
        None
    }

    fn day_matches(&self, day: NaiveDate, start: NaiveDate) -> bool {
        let days = (day - start).num_days();
        if days < 0 {
            return false;
        }
        match self.freq_type {
            1 => day == start,
            4 => days % (self.freq_interval.max(1) as i64) == 0,
            8 => {
                let bit = 1 << day.weekday().num_days_from_sunday();
                let week_of = |d: NaiveDate| (d - start).num_days() + start.weekday().num_days_from_sunday() as i64;
                self.freq_interval & bit != 0
                    && (week_of(day) / 7) % (self.freq_recurrence_factor.max(1) as i64) == 0
            }
            16 => {
                let (y, m) = (day.year(), day.month());
                let dim = if m == 12 {
                    NaiveDate::from_ymd_opt(y + 1, 1, 1)
                } else {
                    NaiveDate::from_ymd_opt(y, m + 1, 1)
                }
                .and_then(|n| n.pred_opt())
                .map(|l| l.day())
                .unwrap_or(31);
                let months = (y * 12 + m as i32) - (start.year() * 12 + start.month() as i32);
                day.day() == (self.freq_interval.max(1) as u32).min(dim)
                    && months % self.freq_recurrence_factor.max(1) == 0
            }
            _ => false,
        }
    }
}

/// Schedule attached to a SQL Agent job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSchedule {
    pub schedule_id: Uuid,
    pub name: String,
    pub kind: ScheduleKind,
    pub enabled: bool,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// W8: integer `schedule_id` of `msdb.dbo.sysschedules` (0 = not assigned yet).
    #[serde(default)]
    pub schedule_no: i32,
    #[serde(default)]
    pub spec: ScheduleSpec,
    #[serde(default = "Utc::now")]
    pub modified_at: DateTime<Utc>,
}

impl JobSchedule {
    pub fn interval(
        name: impl Into<String>,
        interval_secs: u64,
        first_run_at: DateTime<Utc>,
    ) -> CasResult<Self> {
        if interval_secs == 0 {
            return Err(CasError::Invalid(
                "schedule interval_secs must be greater than 0".into(),
            ));
        }
        Ok(Self {
            schedule_id: det::uuid_v4(),
            name: name.into(),
            kind: ScheduleKind::Interval { interval_secs },
            enabled: true,
            next_run_at: Some(first_run_at),
            last_run_at: None,
            created_at: det::now_utc(),
            schedule_no: 0,
            spec: ScheduleSpec::default(),
            modified_at: det::now_utc(),
        })
    }

    pub fn daily(
        name: impl Into<String>,
        hour: u8,
        minute: u8,
        second: u8,
        reference_now: DateTime<Utc>,
    ) -> CasResult<Self> {
        if NaiveTime::from_hms_opt(hour as u32, minute as u32, second as u32).is_none() {
            return Err(CasError::Invalid(format!(
                "invalid daily schedule time {:02}:{:02}:{:02}",
                hour, minute, second
            )));
        }
        let mut sched = Self {
            schedule_id: det::uuid_v4(),
            name: name.into(),
            kind: ScheduleKind::Daily {
                hour,
                minute,
                second,
            },
            enabled: true,
            next_run_at: None,
            last_run_at: None,
            created_at: reference_now,
            schedule_no: 0,
            spec: ScheduleSpec::default(),
            modified_at: det::now_utc(),
        };
        sched.next_run_at = sched.compute_initial_run(reference_now);
        Ok(sched)
    }

    pub fn once(name: impl Into<String>, run_at: DateTime<Utc>) -> Self {
        Self {
            schedule_id: det::uuid_v4(),
            name: name.into(),
            kind: ScheduleKind::Once { run_at },
            enabled: true,
            next_run_at: Some(run_at),
            last_run_at: None,
            created_at: det::now_utc(),
            schedule_no: 0,
            spec: ScheduleSpec::default(),
            modified_at: det::now_utc(),
        }
    }

    /// W8: first run of a `sp_add_schedule`-style schedule (also used after `sp_update_schedule`).
    pub fn from_spec(name: impl Into<String>, spec: ScheduleSpec, enabled: bool) -> Self {
        let now = det::now_utc();
        let mut s = Self {
            schedule_id: det::uuid_v4(),
            name: name.into(),
            kind: if det::is_active() { ScheduleKind::SpecUtc } else { ScheduleKind::Spec },
            enabled,
            next_run_at: None,
            last_run_at: None,
            created_at: now,
            schedule_no: 0,
            spec,
            modified_at: now,
        };
        s.next_run_at = s.compute_next_run(now);
        s
    }

    fn compute_initial_run(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self.kind {
            ScheduleKind::Spec | ScheduleKind::SpecUtc => self.compute_next_run(now),
            ScheduleKind::Interval { .. } => self.next_run_at.or(Some(now)),
            ScheduleKind::Once { run_at } => Some(run_at),
            ScheduleKind::Daily {
                hour,
                minute,
                second,
            } => {
                let target_time =
                    NaiveTime::from_hms_opt(hour as u32, minute as u32, second as u32)?;
                let today_naive = now.date_naive().and_time(target_time);
                let today_utc = Utc.from_utc_datetime(&today_naive);
                if today_utc >= now {
                    Some(today_utc)
                } else {
                    Some(today_utc + ChronoDuration::days(1))
                }
            }
        }
    }

    /// Computes the next run timestamp strictly after `after`.
    pub fn compute_next_run(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self.kind {
            ScheduleKind::SpecUtc => self.spec.next_after(self.created_at.date_naive(), after.naive_utc()).map(|time| time.and_utc()),
            ScheduleKind::Spec => {
                let created = self.created_at.with_timezone(&chrono::Local).date_naive();
                let local_after = after.with_timezone(&chrono::Local).naive_local();
                let next = self.spec.next_after(created, local_after)?;
                use chrono::LocalResult;
                match chrono::Local.from_local_datetime(&next) {
                    LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t.with_timezone(&Utc)),
                    LocalResult::None => Some(Utc.from_utc_datetime(&next)),
                }
            }
            ScheduleKind::Interval { interval_secs } => {
                Some(after + ChronoDuration::seconds(interval_secs as i64))
            }
            ScheduleKind::Daily {
                hour,
                minute,
                second,
            } => {
                let target_time =
                    NaiveTime::from_hms_opt(hour as u32, minute as u32, second as u32)?;
                let today_naive = after.date_naive().and_time(target_time);
                let today_utc = Utc.from_utc_datetime(&today_naive);
                if today_utc > after {
                    Some(today_utc)
                } else {
                    Some(today_utc + ChronoDuration::days(1))
                }
            }
            ScheduleKind::Once { .. } => None,
        }
    }

    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.enabled && self.next_run_at.map(|t| t <= now).unwrap_or(false)
    }
}

/// Execution outcome status for a job or step run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobRunStatus {
    Succeeded,
    Failed,
    Retry,
    Canceled,
}

impl std::fmt::Display for JobRunStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobRunStatus::Succeeded => write!(f, "Succeeded"),
            JobRunStatus::Failed => write!(f, "Failed"),
            JobRunStatus::Retry => write!(f, "Retry"),
            JobRunStatus::Canceled => write!(f, "Canceled"),
        }
    }
}

/// Historical execution log entry (`msdb.dbo.sysjobhistory`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobHistoryEntry {
    pub run_id: Uuid,
    pub job_id: Uuid,
    pub step_id: u32,
    pub status: JobRunStatus,
    pub message: String,
    pub started_at: DateTime<Utc>,
    pub duration_ms: u64,
}

pub fn log_job_start(name: &str, invoker: &str) {
    AGENT.write(Level::Info, &format!("Trabalho '{name}' iniciado por {invoker}."));
}

/// Fim do trabalho no log do Agent. O texto do erro fica só no histórico: pode citar o comando, com senha.
pub fn log_job_end(name: &str, entries: &[JobHistoryEntry]) {
    for step in entries.iter().filter(|entry| entry.step_id != 0 && entry.status == JobRunStatus::Failed) {
        AGENT.write(Level::Error, &format!("Trabalho '{name}': o passo {} falhou. Veja o histórico do trabalho.", step.step_id));
    }
    let Some(end) = entries.iter().rfind(|entry| entry.step_id == 0) else { return };
    let (level, outcome) = match end.status {
        JobRunStatus::Succeeded => (Level::Info, "terminou com êxito"),
        JobRunStatus::Canceled => (Level::Warning, "foi cancelado"),
        _ => (Level::Error, "falhou"),
    };
    AGENT.write(level, &format!("Trabalho '{name}' {outcome}, em {} ms.", end.duration_ms));
}

/// SQL Agent job definition (`msdb.dbo.sysjobs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub job_id: Uuid,
    pub name: String,
    pub description: String,
    pub owner: String,
    pub category: String,
    pub enabled: bool,
    pub steps: Vec<JobStep>,
    pub schedules: Vec<JobSchedule>,
    pub notify_operator: Option<String>,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
    // W8: remaining msdb.dbo.sysjobs columns.
    #[serde(default = "default_one")]
    pub start_step_id: i32,
    #[serde(default)]
    pub delete_level: i32,
    #[serde(default = "default_two")]
    pub notify_level_eventlog: i32,
    #[serde(default)]
    pub notify_level_email: i32,
    #[serde(default)]
    pub notify_level_netsend: i32,
    #[serde(default)]
    pub notify_level_page: i32,
    #[serde(default)]
    pub notify_email_operator: Option<String>,
    #[serde(default)]
    pub notify_netsend_operator: Option<String>,
    #[serde(default)]
    pub notify_page_operator: Option<String>,
    /// W8: set by `sp_add_jobserver` (row in `sysjobservers`).
    #[serde(default)]
    pub server_attached: bool,
    #[serde(default = "default_one")]
    pub version_number: i32,
}

fn default_one() -> i32 {
    1
}

fn default_two() -> i32 {
    2
}

/// SQL Agent alert (`msdb.dbo.sysalerts`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    /// W8: integer `id` of `sysalerts`.
    #[serde(default)]
    pub no: i32,
    #[serde(default)]
    pub delay_between_responses: i32,
    #[serde(default)]
    pub notification_message: Option<String>,
    #[serde(default)]
    pub include_event_description: i32,
    #[serde(default)]
    pub event_description_keyword: Option<String>,
    #[serde(default)]
    pub performance_condition: Option<String>,
    #[serde(default)]
    pub category_name: Option<String>,
    pub alert_id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub severity: Option<u8>,
    pub message_id: Option<i32>,
    pub database_name: Option<String>,
    pub job_id: Option<Uuid>,
    pub operator_name: Option<String>,
    pub occurrence_count: u64,
    pub last_occurrence: Option<DateTime<Utc>>,
}

/// SQL Agent operator (`msdb.dbo.sysoperators`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operator {
    /// W8: integer `id` of `sysoperators`.
    #[serde(default)]
    pub no: i32,
    #[serde(default)]
    pub pager_days: i32,
    /// W8: weekday start/end, saturday start/end, sunday start/end (hhmmss); empty = SQL Server defaults.
    #[serde(default)]
    pub pager_times: Vec<i32>,
    #[serde(default)]
    pub category_name: Option<String>,
    pub operator_id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub email_address: Option<String>,
    pub pager_address: Option<String>,
    pub netsend_address: Option<String>,
}

/// W8: user-defined row of `msdb.dbo.syscategories` (`class`: 1 job, 2 alert, 3 operator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRec {
    pub id: i32,
    pub class: i32,
    pub ctype: i32,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AgentStore {
    jobs: HashMap<Uuid, Job>,
    history: Vec<JobHistoryEntry>,
    alerts: HashMap<Uuid, Alert>,
    operators: HashMap<Uuid, Operator>,
    /// W8: master catalog of schedules (`sysschedules`); `Job::schedules` holds the attached copies.
    #[serde(default)]
    schedules: Vec<JobSchedule>,
    #[serde(default)]
    categories: Vec<CategoryRec>,
    /// W8: history rows removed by `sp_purge_jobhistory` (keeps `instance_id` monotonic).
    #[serde(default)]
    purged: i64,
    /// AGT: (alert name, operator name, notification_method) rows of `sysnotifications`.
    #[serde(default)]
    notifications: Vec<(String, String, i32)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    raft_owners: BTreeMap<Uuid, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    raft_runs: BTreeMap<Uuid, RaftRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RaftRun {
    id: Uuid,
    next_step: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftJobWork {
    Start { job: Uuid, schedule: Uuid, due: DateTime<Utc> },
    Step { job: Uuid, run: Uuid, step: u32 },
}

pub struct RaftJobStep {
    pub owner: String,
    pub principal_id: i32,
    pub command: String,
}

// AGT: T-SQL surface (msdb tables, sp_* procedures, job runner).
mod tsql;
pub use tsql::{execute_job, unsupported_subsystem, AgentTable, Param, ProcOut};

/// Persistent SQL Server Agent manager backed by `<data_dir>/msdb_agent.json`.
pub struct AgentManager {
    data_dir: Option<PathBuf>,
    store: AgentStore,
    /// W8: text for "The Job was invoked by ..." in the job outcome history row.
    invoker: String,
    /// Estado em vigor para onde uma gravação recusada volta: o do disco, mais as agendas armadas na abertura
    /// e as execuções ainda não gravadas. `invoker` fica fora.
    saved: AgentStore,
}

impl AgentManager {
    /// Opens or initializes an `AgentManager` persisted in `<data_dir>/msdb_agent.json`.
    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        let mut manager = Self::open_for_raft(data_dir)?;
        manager.arm_startup_schedules();
        manager.saved = manager.store.clone();
        Ok(manager)
    }

    /// Reabre exatamente o estado persistido; só o log Raft avança agendas.
    pub fn open_for_raft(data_dir: PathBuf) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let path = data_dir.join(AGENT_FILE_NAME);
        let store = if path.try_exists()? {
            let raw = std::fs::read_to_string(&path)?;
            serde_json::from_str(&raw)?
        } else {
            AgentStore::default()
        };
        Ok(Self {
            data_dir: Some(data_dir),
            store: store.clone(),
            invoker: "User sa".to_string(),
            saved: store,
        })
    }

    /// Creates an in-memory `AgentManager` (useful for ephemeral instances or unit tests).
    pub fn in_memory() -> Self {
        Self {
            data_dir: None,
            store: AgentStore::default(),
            invoker: "User sa".to_string(),
            saved: AgentStore::default(),
        }
    }

    pub fn store_path(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|d| d.join(AGENT_FILE_NAME))
    }

    fn persist(&mut self) -> CasResult<()> {
        let result = (|| -> CasResult<()> {
            det::ensure_writable()?;
            let Some(dir) = &self.data_dir else {
                return Ok(());
            };
            std::fs::create_dir_all(dir)?;
            let target = dir.join(AGENT_FILE_NAME);
            let tmp = dir.join(format!("{}.tmp.{}", AGENT_FILE_NAME, det::uuid_v4()));
            let json = serde_json::to_string_pretty(&self.store)?;
            write_atomic(&tmp, &target, json.as_bytes())?;
            Ok(())
        })();
        if let Err(error) = result {
            self.store = self.saved.clone();
            return Err(error);
        }
        self.saved = self.store.clone();
        Ok(())
    }

    /// Registro de execução que já aconteceu: se a gravação falhar, fica na memória para a próxima, senão o
    /// trabalho rodaria de novo. No Raft volta atrás, para a reaplicação do log refazer e gravar.
    fn persist_run(&mut self) -> CasResult<()> {
        let ran = self.store.clone();
        let result = self.persist();
        if result.is_err() && !det::is_active() {
            self.store = ran.clone();
            self.saved = ran;
        }
        result
    }

    /// Creates a new SQL Agent job and persists it.
    pub fn create_job(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        owner: impl Into<String>,
    ) -> CasResult<Job> {
        let job = self.create_job_in_memory(name.into(), description.into(), owner.into())?;
        self.persist()?;
        Ok(job)
    }

    fn create_job_in_memory(&mut self, name: String, description: String, owner: String) -> CasResult<Job> {
        if name.trim().is_empty() {
            return Err(CasError::Invalid("job name cannot be empty".into()));
        }
        if self
            .store
            .jobs
            .values()
            .any(|j| j.name.eq_ignore_ascii_case(&name))
        {
            return Err(CasError::Invalid(format!("job '{}' already exists", name)));
        }
        let now = det::now_utc();
        let job = Job {
            job_id: det::uuid_v4(),
            name,
            description,
            owner,
            category: "[Uncategorized (Local)]".to_string(),
            enabled: true,
            steps: Vec::new(),
            schedules: Vec::new(),
            notify_operator: None,
            created_at: now,
            modified_at: now,
            start_step_id: 1,
            delete_level: 0,
            notify_level_eventlog: 2,
            notify_level_email: 0,
            notify_level_netsend: 0,
            notify_level_page: 0,
            notify_email_operator: None,
            notify_netsend_operator: None,
            notify_page_operator: None,
            server_attached: false,
            version_number: 1,
        };
        self.store.jobs.insert(job.job_id, job.clone());
        Ok(job)
    }

    /// Deletes a job by its `job_id`.
    pub fn delete_job(&mut self, job_id: Uuid) -> CasResult<()> {
        if self.store.jobs.remove(&job_id).is_none() {
            return Err(CasError::NotFound(format!("job {}", job_id)));
        }
        self.persist()
    }

    /// Looks up a job by `job_id`.
    pub fn get_job(&self, job_id: Uuid) -> Option<&Job> {
        self.store.jobs.get(&job_id)
    }

    /// Looks up a job by name (case-insensitive).
    pub fn get_job_by_name(&self, name: &str) -> Option<&Job> {
        self.store
            .jobs
            .values()
            .find(|j| j.name.eq_ignore_ascii_case(name))
    }

    /// Adds a step to an existing job.
    pub fn add_step(&mut self, job_id: Uuid, step: JobStep) -> CasResult<()> {
        if step.step_id == 0 {
            return Err(CasError::Invalid("step_id must be >= 1".into()));
        }
        let job = self
            .store
            .jobs
            .get_mut(&job_id)
            .ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?;
        if job.steps.iter().any(|s| s.step_id == step.step_id) {
            return Err(CasError::Invalid(format!(
                "step_id {} already exists on job '{}'",
                step.step_id, job.name
            )));
        }
        job.steps.push(step);
        job.steps.sort_by_key(|s| s.step_id);
        job.modified_at = det::now_utc();
        self.persist()
    }

    /// Attaches a schedule to an existing job.
    pub fn add_schedule(&mut self, job_id: Uuid, mut schedule: JobSchedule) -> CasResult<()> {
        if schedule.schedule_no == 0 {
            // W8: register in the master `sysschedules` catalog.
            schedule.schedule_no = self.store.schedules.iter().map(|s| s.schedule_no).max().unwrap_or(0) + 1;
            self.store.schedules.push(schedule.clone());
        }
        let job = self
            .store
            .jobs
            .get_mut(&job_id)
            .ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?;
        job.schedules.push(schedule);
        job.modified_at = det::now_utc();
        self.persist()
    }

    /// Enables or disables a job.
    pub fn enable_job(&mut self, job_id: Uuid, enabled: bool) -> CasResult<()> {
        let job = self
            .store
            .jobs
            .get_mut(&job_id)
            .ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?;
        job.enabled = enabled;
        job.modified_at = det::now_utc();
        self.persist()
    }

    /// Records a history entry and persists it.
    pub fn record_history(&mut self, entry: JobHistoryEntry) -> CasResult<()> {
        self.store.history.push(entry);
        self.persist_run()
    }

    /// Returns all registered jobs sorted by name.
    pub fn list_jobs(&self) -> Vec<Job> {
        let mut jobs: Vec<Job> = self.store.jobs.values().cloned().collect();
        jobs.sort_by_key(|a| a.name.to_lowercase());
        jobs
    }

    /// Returns job history entries, optionally filtered by `job_id`.
    pub fn get_history(&self, job_id: Option<Uuid>) -> Vec<JobHistoryEntry> {
        self.store
            .history
            .iter()
            .filter(|h| job_id.map(|id| h.job_id == id).unwrap_or(true))
            .cloned()
            .collect()
    }

    /// Creates and persists an operator.
    pub fn create_operator(
        &mut self,
        name: impl Into<String>,
        email_address: Option<String>,
    ) -> CasResult<Operator> {
        let op = self.create_operator_in_memory(name.into(), email_address)?;
        self.persist()?;
        Ok(op)
    }

    fn create_operator_in_memory(&mut self, name: String, email_address: Option<String>) -> CasResult<Operator> {
        if self
            .store
            .operators
            .values()
            .any(|o| o.name.eq_ignore_ascii_case(&name))
        {
            return Err(CasError::Invalid(format!(
                "operator '{}' already exists",
                name
            )));
        }
        let no = self.store.operators.values().map(|o| o.no).max().unwrap_or(0) + 1;
        let op = Operator {
            no,
            operator_id: det::uuid_v4(),
            name,
            enabled: true,
            email_address,
            pager_address: None,
            netsend_address: None,
            ..Default::default()
        };
        self.store.operators.insert(op.operator_id, op.clone());
        Ok(op)
    }

    pub fn list_operators(&self) -> Vec<Operator> {
        let mut ops: Vec<Operator> = self.store.operators.values().cloned().collect();
        ops.sort_by_key(|a| a.name.to_lowercase());
        ops
    }

    pub fn delete_operator(&mut self, operator_id: Uuid) -> CasResult<()> {
        if self.store.operators.remove(&operator_id).is_none() {
            return Err(CasError::NotFound(format!("operator {}", operator_id)));
        }
        self.persist()
    }

    /// Creates and persists an alert.
    pub fn create_alert(&mut self, alert: Alert) -> CasResult<Alert> {
        if self
            .store
            .alerts
            .values()
            .any(|a| a.name.eq_ignore_ascii_case(&alert.name))
        {
            return Err(CasError::Invalid(format!(
                "alert '{}' already exists",
                alert.name
            )));
        }
        self.store.alerts.insert(alert.alert_id, alert.clone());
        self.persist()?;
        Ok(alert)
    }

    pub fn list_alerts(&self) -> Vec<Alert> {
        let mut alerts: Vec<Alert> = self.store.alerts.values().cloned().collect();
        alerts.sort_by_key(|a| a.name.to_lowercase());
        alerts
    }

    /// Records an occurrence for any enabled alert matching `severity` or `message_id`.
    pub fn trigger_matching_alerts(
        &mut self,
        severity: Option<u8>,
        message_id: Option<i32>,
        database: Option<&str>,
    ) -> CasResult<Vec<Alert>> {
        let now = det::now_utc();
        let mut triggered = Vec::new();
        for alert in self.store.alerts.values_mut() {
            if !alert.enabled {
                continue;
            }
            let db_match = match (&alert.database_name, database) {
                (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
                (Some(_), None) => false,
                (None, _) => true,
            };
            let sev_match = alert.severity.is_some() && alert.severity == severity;
            let msg_match = alert.message_id.is_some() && alert.message_id == message_id;
            if db_match && (sev_match || msg_match) {
                alert.occurrence_count += 1;
                alert.last_occurrence = Some(now);
                triggered.push(alert.clone());
            }
        }
        if !triggered.is_empty() {
            self.persist()?;
        }
        Ok(triggered)
    }

    /// Returns all enabled jobs with at least one enabled schedule due at or before `now`.
    pub fn due_jobs(&self, now: DateTime<Utc>) -> Vec<Job> {
        let mut due: Vec<Job> = self
            .store
            .jobs
            .values()
            .filter(|j| j.enabled && j.schedules.iter().any(|s| s.is_due(now)))
            .cloned()
            .collect();
        due.sort_by_key(|job| (job.name.to_lowercase(), job.job_id));
        due
    }

    pub fn next_raft_work(&self, now: DateTime<Utc>) -> Option<RaftJobWork> {
        if let Some((&job, run)) = self.store.raft_runs.first_key_value() {
            return Some(RaftJobWork::Step { job, run: run.id, step: run.next_step });
        }
        self.due_jobs(now).into_iter().filter(|job| self.store.raft_owners.contains_key(&job.job_id) && !job.steps.is_empty())
            .find_map(|job| job.schedules.iter().filter(|schedule| schedule.kind == ScheduleKind::SpecUtc && schedule.is_due(now))
                .filter_map(|schedule| Some((schedule.next_run_at?, schedule.schedule_id))).min()
                .map(|(due, schedule)| RaftJobWork::Start { job: job.job_id, schedule, due }))
    }

    pub fn raft_job_owner(&self, job: Uuid) -> Option<(&str, i32)> {
        Some((&self.store.jobs.get(&job)?.owner, *self.store.raft_owners.get(&job)?))
    }

    pub fn conversion_incompatible_schedules(&self) -> impl Iterator<Item = &JobSchedule> {
        self.store.schedules.iter().filter(|schedule| schedule.kind != ScheduleKind::SpecUtc)
    }

    pub fn conversion_running_jobs(&self) -> impl Iterator<Item = Uuid> + '_ { self.store.raft_runs.keys().copied() }

    /// A conversão já conferiu o trabalho e o principal no catálogo da cópia privada.
    pub fn bind_converted_raft_jobs(&mut self, owners: BTreeMap<Uuid, i32>) -> CasResult<()> {
        if owners.keys().any(|job| !self.store.jobs.contains_key(job)) || !self.store.raft_runs.is_empty() {
            return Err(raft_agent_error("Trabalho de conversão ausente ou ainda em execução."));
        }
        self.store.raft_owners = owners;
        self.persist()
    }

    pub fn start_raft_job(&mut self, job: Uuid, run: Uuid, scheduled: Option<(Uuid, DateTime<Utc>)>, now: DateTime<Utc>, authorized: bool) -> CasResult<()> {
        if self.store.raft_runs.values().any(|active| active.id == run)
            || self.store.history.iter().any(|entry| entry.run_id == run)
        { return Ok(()); }
        let current = self.store.jobs.get(&job).filter(|job| self.store.raft_owners.contains_key(&job.job_id))
            .ok_or_else(|| raft_agent_error("Job não configurado para Raft."))?;
        if scheduled.is_some_and(|(id, due)| !current.schedules.iter().any(|schedule| schedule.schedule_id == id
            && schedule.kind == ScheduleKind::SpecUtc && schedule.next_run_at == Some(due) && schedule.is_due(now)))
        { return Ok(()); }
        if !current.enabled || self.store.raft_runs.contains_key(&job) || current.steps.is_empty() {
            if scheduled.is_some() { return Ok(()); }
            return Err(raft_agent_error("Job desabilitado, sem passos ou já em execução."));
        }
        let current = current.clone();
        if !authorized {
            if scheduled.is_none() { return Err(raft_agent_error("Autoridade do proprietário indisponível.")); }
            return self.finish_scheduled_job(&current, now, vec![JobHistoryEntry {
                run_id: run, job_id: job, step_id: 0, status: JobRunStatus::Failed,
                message: "Autoridade do proprietário indisponível.".into(), started_at: now, duration_ms: 0,
            }]);
        }
        let first = current.steps.first().ok_or_else(invalid_raft_cursor)?;
        self.store.raft_runs.insert(job, RaftRun { id: run, next_step: first.step_id });
        if scheduled.is_some() {
            self.finish_scheduled_job(&current, now, Vec::new())
        } else {
            self.persist()
        }
    }

    pub fn raft_job_step(&self, job: Uuid, run: Uuid, step: u32) -> CasResult<Option<RaftJobStep>> {
        if !self.store.raft_runs.get(&job).is_some_and(|active| active.id == run && active.next_step == step) {
            return Ok(None);
        }
        let job = self.store.jobs.get(&job).ok_or_else(invalid_raft_cursor)?;
        let principal_id = *self.store.raft_owners.get(&job.job_id).ok_or_else(invalid_raft_cursor)?;
        let step = job.steps.iter().find(|item| item.step_id == step).ok_or_else(invalid_raft_cursor)?;
        Ok(Some(RaftJobStep { owner: job.owner.clone(), principal_id, command: step.command.clone() }))
    }

    pub fn finish_raft_step(&mut self, job: Uuid, run: Uuid, step: u32, status: JobRunStatus, now: DateTime<Utc>) -> CasResult<()> {
        if self.raft_job_step(job, run, step)?.is_none() { return Ok(()); }
        let steps = &self.store.jobs[&job].steps;
        let position = steps.iter().position(|item| item.step_id == step).ok_or_else(invalid_raft_cursor)?;
        let next = if status == JobRunStatus::Succeeded && steps[position].on_success == StepAction::GoToNextStep {
            steps.get(position + 1).map(|item| item.step_id)
        } else { None };
        let entry = |step_id| JobHistoryEntry { run_id: run, job_id: job, step_id, status,
            message: status.to_string(), started_at: now, duration_ms: 0 };
        let mut entries = vec![entry(step)];
        if let Some(next_step) = next {
            self.store.raft_runs.insert(job, RaftRun { id: run, next_step });
        } else {
            self.store.raft_runs.remove(&job);
            entries.push(entry(0));
        }
        self.record_run(job, entries)
    }

    /// Synchronously executes a job's steps using `executor(database, command)` with full retry
    /// and step-transition handling, recording every attempt and a final job outcome in history.
    pub fn run_job_sync<F>(&mut self, job_id: Uuid, mut executor: F) -> CasResult<Vec<JobHistoryEntry>>
    where
        F: FnMut(&str, &str) -> Result<String, String>,
    {
        let job = self
            .store
            .jobs
            .get(&job_id)
            .cloned()
            .ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?;

        let run_id = det::uuid_v4();
        let job_start_time = det::now_utc();
        let job_timer = Instant::now();
        let mut entries = Vec::new();

        if job.steps.is_empty() {
            let summary = JobHistoryEntry {
                run_id,
                job_id,
                step_id: 0,
                status: JobRunStatus::Succeeded,
                message: format!("Job '{}' succeeded (no steps configured).", job.name),
                started_at: job_start_time,
                duration_ms: job_timer.elapsed().as_millis() as u64,
            };
            entries.push(summary);
            self.store.history.extend(entries.clone());
            self.persist_run()?;
            return Ok(entries);
        }

        let mut current_idx: usize = 0;
        let mut transitions: usize = 0;
        let final_status: JobRunStatus;
        let final_message: String;

        loop {
            if transitions >= MAX_STEP_TRANSITIONS {
                final_status = JobRunStatus::Canceled;
                final_message = format!(
                    "Job '{}' canceled: exceeded max step transitions ({}).",
                    job.name, MAX_STEP_TRANSITIONS
                );
                break;
            }
            transitions += 1;

            let step = &job.steps[current_idx];
            let max_attempts = step.retry_attempts + 1;
            let mut step_succeeded = false;
            let mut last_msg = String::new();

            for attempt in 1..=max_attempts {
                let started_at = det::now_utc();
                let timer = Instant::now();
                match executor(&step.database, &step.command) {
                    Ok(msg) => {
                        step_succeeded = true;
                        last_msg = msg.clone();
                        entries.push(JobHistoryEntry {
                            run_id,
                            job_id,
                            step_id: step.step_id,
                            status: JobRunStatus::Succeeded,
                            message: msg,
                            started_at,
                            duration_ms: timer.elapsed().as_millis() as u64,
                        });
                        break;
                    }
                    Err(err_msg) => {
                        last_msg = err_msg.clone();
                        let will_retry = attempt < max_attempts;
                        entries.push(JobHistoryEntry {
                            run_id,
                            job_id,
                            step_id: step.step_id,
                            status: if will_retry {
                                JobRunStatus::Retry
                            } else {
                                JobRunStatus::Failed
                            },
                            message: if will_retry {
                                format!(
                                    "Attempt {}/{} failed: {} (retrying)",
                                    attempt, max_attempts, err_msg
                                )
                            } else {
                                err_msg
                            },
                            started_at,
                            duration_ms: timer.elapsed().as_millis() as u64,
                        });
                        if will_retry && step.retry_interval_secs > 0 {
                            std::thread::sleep(Duration::from_secs(step.retry_interval_secs));
                        }
                    }
                }
            }

            let action = if step_succeeded {
                step.on_success
            } else {
                step.on_fail
            };

            match resolve_next_step(&job.steps, current_idx, action) {
                StepTransition::Next(next_idx) => {
                    current_idx = next_idx;
                }
                StepTransition::Finish(status) => {
                    final_status = status;
                    final_message = format!(
                        "Job '{}' finished with status {} at step {} ('{}'): {}",
                        job.name, status, step.step_id, step.step_name, last_msg
                    );
                    break;
                }
            }
        }

        entries.push(JobHistoryEntry {
            run_id,
            job_id,
            step_id: 0,
            status: final_status,
            message: final_message,
            started_at: job_start_time,
            duration_ms: job_timer.elapsed().as_millis() as u64,
        });

        self.store.history.extend(entries.clone());
        self.persist_run()?;
        Ok(entries)
    }

    /// Asynchronously executes a single job using an async callback `executor(database, command)`.
    pub async fn run_job_async<F, Fut>(
        &mut self,
        job_id: Uuid,
        executor: F,
    ) -> CasResult<Vec<JobHistoryEntry>>
    where
        F: FnMut(String, String) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let job = self
            .store
            .jobs
            .get(&job_id)
            .cloned()
            .ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?;

        let entries = Self::execute_steps(&job, executor).await;
        self.store.history.extend(entries.iter().cloned());
        self.persist_run()?;
        Ok(entries)
    }

    pub async fn execute_steps<F, Fut>(job: &Job, mut executor: F) -> Vec<JobHistoryEntry>
    where
        F: FnMut(String, String) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let job_id = job.job_id;
        let run_id = det::uuid_v4();
        let job_start_time = det::now_utc();
        let job_timer = Instant::now();
        let mut entries = Vec::new();

        if job.steps.is_empty() {
            let summary = JobHistoryEntry {
                run_id,
                job_id,
                step_id: 0,
                status: JobRunStatus::Succeeded,
                message: format!("Job '{}' succeeded (no steps configured).", job.name),
                started_at: job_start_time,
                duration_ms: job_timer.elapsed().as_millis() as u64,
            };
            entries.push(summary);
            return entries;
        }

        let mut current_idx: usize = 0;
        let mut transitions: usize = 0;
        let final_status: JobRunStatus;
        let final_message: String;

        loop {
            if transitions >= MAX_STEP_TRANSITIONS {
                final_status = JobRunStatus::Canceled;
                final_message = format!(
                    "Job '{}' canceled: exceeded max step transitions ({}).",
                    job.name, MAX_STEP_TRANSITIONS
                );
                break;
            }
            transitions += 1;

            let step = &job.steps[current_idx];
            let max_attempts = step.retry_attempts + 1;
            let mut step_succeeded = false;
            let mut last_msg = String::new();

            for attempt in 1..=max_attempts {
                let started_at = det::now_utc();
                let timer = Instant::now();
                // AGT: only TSQL steps run (see tsql::unsupported_subsystem).
                let step_res = match unsupported_subsystem(step) {
                    Some(e) => Err(e),
                    None => executor(step.database.clone(), step.command.clone()).await,
                };
                match step_res {
                    Ok(msg) => {
                        step_succeeded = true;
                        last_msg = msg.clone();
                        entries.push(JobHistoryEntry {
                            run_id,
                            job_id,
                            step_id: step.step_id,
                            status: JobRunStatus::Succeeded,
                            message: msg,
                            started_at,
                            duration_ms: timer.elapsed().as_millis() as u64,
                        });
                        break;
                    }
                    Err(err_msg) => {
                        last_msg = err_msg.clone();
                        let will_retry = attempt < max_attempts;
                        entries.push(JobHistoryEntry {
                            run_id,
                            job_id,
                            step_id: step.step_id,
                            status: if will_retry {
                                JobRunStatus::Retry
                            } else {
                                JobRunStatus::Failed
                            },
                            message: if will_retry {
                                format!(
                                    "Attempt {}/{} failed: {} (retrying)",
                                    attempt, max_attempts, err_msg
                                )
                            } else {
                                err_msg
                            },
                            started_at,
                            duration_ms: timer.elapsed().as_millis() as u64,
                        });
                        if will_retry && step.retry_interval_secs > 0 {
                            tokio::time::sleep(Duration::from_secs(step.retry_interval_secs)).await;
                        }
                    }
                }
            }

            let action = if step_succeeded {
                step.on_success
            } else {
                step.on_fail
            };

            match resolve_next_step(&job.steps, current_idx, action) {
                StepTransition::Next(next_idx) => {
                    current_idx = next_idx;
                }
                StepTransition::Finish(status) => {
                    final_status = status;
                    // AGT: same wording as SQL Server / tsql::execute_job (the scheduler is the invoker here).
                    let _ = last_msg;
                    final_message = format!(
                        "The job {}.  The Job was invoked by Schedule.  The last step to run was step {} ({}).",
                        if status == JobRunStatus::Succeeded { "succeeded" } else { "failed" },
                        step.step_id, step.step_name
                    );
                    break;
                }
            }
        }

        entries.push(JobHistoryEntry {
            run_id,
            job_id,
            step_id: 0,
            status: final_status,
            message: final_message,
            started_at: job_start_time,
            duration_ms: job_timer.elapsed().as_millis() as u64,
        });

        entries
    }

    pub fn finish_scheduled_job(&mut self, job: &Job, now: DateTime<Utc>, entries: Vec<JobHistoryEntry>) -> CasResult<()> {
        if let Some(stored) = self.store.jobs.get_mut(&job.job_id) {
            for sched in &mut stored.schedules {
                if sched.is_due(now) && job.schedules.contains(sched) {
                    sched.last_run_at = Some(now);
                    sched.next_run_at = sched.compute_next_run(now);
                    if sched.next_run_at.is_none() && sched.kind != ScheduleKind::Spec {
                        sched.enabled = false;
                    }
                }
            }
            stored.modified_at = stored.modified_at.max(now);
        }
        self.store.history.extend(entries);
        self.persist_run()
    }

    /// Executes all jobs due at `now` using the async `executor(database, command)` callback,
    /// advances each triggered schedule's `next_run_at`, persists state, and returns all history entries.
    pub async fn execute_due_jobs<F, Fut>(
        &mut self,
        now: DateTime<Utc>,
        mut executor: F,
    ) -> CasResult<Vec<JobHistoryEntry>>
    where
        F: FnMut(String, String) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let due = self.due_jobs(now);
        let mut all_entries = Vec::new();
        for job in due {
            let entries = Self::execute_steps(&job, &mut executor).await;
            all_entries.extend(entries.iter().cloned());
            self.finish_scheduled_job(&job, now, entries)?;
        }
        Ok(all_entries)
    }
}

enum StepTransition {
    Next(usize),
    Finish(JobRunStatus),
}

fn resolve_next_step(steps: &[JobStep], current_idx: usize, action: StepAction) -> StepTransition {
    match action {
        StepAction::QuitWithSuccess => StepTransition::Finish(JobRunStatus::Succeeded),
        StepAction::QuitWithFailure => StepTransition::Finish(JobRunStatus::Failed),
        StepAction::GoToNextStep => {
            if current_idx + 1 < steps.len() {
                StepTransition::Next(current_idx + 1)
            } else {
                StepTransition::Finish(JobRunStatus::Succeeded)
            }
        }
        StepAction::GoToStep(target_id) => {
            if let Some(idx) = steps.iter().position(|s| s.step_id == target_id) {
                StepTransition::Next(idx)
            } else {
                StepTransition::Finish(JobRunStatus::Failed)
            }
        }
    }
}

fn raft_agent_error(message: &str) -> CasError {
    CasError::Sql { number: 40510, message: message.into() }
}

fn invalid_raft_cursor() -> CasError {
    CasError::Storage("Cursor persistido do Agent Raft inconsistente.".into())
}

fn write_atomic(tmp: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    {
        let mut f = std::fs::File::create(tmp)?;
        use std::io::Write;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(windows)]
    if det::is_active() {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let (src, dst) = (wide(tmp), wide(target));
        const REPLACE_EXISTING: u32 = 1;
        const WRITE_THROUGH: u32 = 8;
        // SAFETY: os buffers UTF-16 terminados em zero vivem durante a chamada.
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), REPLACE_EXISTING | WRITE_THROUGH) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(());
    }
    cassql_core::replace::replace_file(tmp, target).inspect_err(|_| { let _ = std::fs::remove_file(tmp); })?;
    #[cfg(unix)]
    if det::is_active() { std::fs::File::open(target.parent().unwrap_or(Path::new(".")))?.sync_all()?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_types::{SqlType, SqlValue};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[test]
    fn raft_agendas_desempatam_nomes_unicode_e_horarios_iguais() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let mut fixture = AgentManager::in_memory();
        // A unicidade ASCII admite os dois nomes; a ordenação Unicode os iguala.
        let mut first = fixture.create_job("Árvore", "", "sa").unwrap();
        let mut second = fixture.create_job("árvore", "", "sa").unwrap();
        let mut earlier = fixture.create_job("Beta", "", "sa").unwrap();
        first.job_id = Uuid::from_u128(1);
        second.job_id = Uuid::from_u128(2);
        earlier.job_id = Uuid::from_u128(3);
        for (job, schedule_id) in [(&mut first, 11), (&mut second, 12), (&mut earlier, 13)] {
            job.steps.push(JobStep::new(1, "Leitura", "master", "SELECT 1"));
            let mut schedule = JobSchedule::from_spec("Agenda", ScheduleSpec::default(), true);
            schedule.kind = ScheduleKind::SpecUtc;
            schedule.next_run_at = Some(now);
            schedule.schedule_id = Uuid::from_u128(schedule_id);
            job.schedules.push(schedule);
        }
        let mut tied_schedule = first.schedules[0].clone();
        tied_schedule.schedule_id = Uuid::from_u128(10);
        first.schedules.push(tied_schedule);

        for (jobs, reverse_schedules) in [([&first, &second, &earlier], false), ([&earlier, &second, &first], true)] {
            let mut replica = AgentManager::in_memory();
            for job in jobs {
                let mut job = job.clone();
                if reverse_schedules {
                    job.schedules.reverse();
                }
                replica.store.raft_owners.insert(job.job_id, 1);
                replica.store.jobs.insert(job.job_id, job);
            }
            let order: Vec<_> = replica.due_jobs(now).into_iter().map(|job| job.job_id).collect();
            assert_eq!(order, [earlier.job_id, first.job_id, second.job_id]);

            replica.enable_job(earlier.job_id, false).unwrap();
            assert!(replica.next_raft_work(now) == Some(RaftJobWork::Start {
                job: first.job_id, schedule: Uuid::from_u128(10), due: now,
            }));
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cassql_agent_{}_{}", tag, Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn msdb_agent_preso_nao_repete_execucao_ja_feita() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_dir("preso_execucao");
        let mut manager = AgentManager::open(dir.clone()).unwrap();
        let id = manager.create_job("partida", "", "sa").unwrap().job_id;
        let spec = ScheduleSpec { freq_type: 64, ..Default::default() };
        manager.add_schedule(id, JobSchedule::from_spec("ao iniciar", spec, true)).unwrap();
        drop(manager);
        let mut manager = AgentManager::open(dir.clone()).unwrap();
        let now = Utc::now() + chrono::Duration::seconds(1);
        let job = manager.due_jobs(now).remove(0);
        let held = std::fs::OpenOptions::new().read(true).share_mode(1)
            .open(manager.store_path().unwrap()).unwrap();
        assert!(manager.finish_scheduled_job(&job, now, Vec::new()).is_err());
        assert!(manager.due_jobs(now).is_empty(), "a execução feita não pode voltar a vencer");
        assert!(manager.create_job("fantasma", "", "sa").is_err());
        assert!(manager.due_jobs(now).is_empty(), "comando recusado não pode rearmar nem desfazer a execução");
        drop(held);
        manager.create_job("depois", "", "sa").unwrap();
        drop(manager);
        let reopened = AgentManager::open_for_raft(dir.clone()).unwrap();
        assert!(reopened.get_job_by_name("partida").unwrap().schedules[0].last_run_at.is_some());
        assert!(reopened.get_job_by_name("fantasma").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn msdb_agent_preso_reverte_job_sem_apagar_invoker() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_dir("preso");
        let mut manager = AgentManager::open(dir.clone()).unwrap();
        manager.create_job("gravado", "", "sa").unwrap();
        let path = manager.store_path().unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
        assert!(manager.call_proc("sp_add_job", &[named("job_name", s("fantasma"))], "operador").is_err());
        assert!(manager.get_job_by_name("fantasma").is_none());
        assert_eq!(manager.invoker(), "User operador");
        drop(held);
        assert!(std::fs::read_dir(&dir).unwrap().all(|file| !file.unwrap().file_name().to_string_lossy().contains(".tmp.")), "sobrou temporário");

        drop(manager);
        assert!(AgentManager::open(dir.clone()).unwrap().get_job_by_name("fantasma").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_job_crud_and_persistence() {
        let dir = temp_dir("persist");
        let job_id = {
            let mut mgr = AgentManager::open(dir.clone()).unwrap();
            let job = mgr
                .create_job("NightlyBackup", "Full backup of production", "sa")
                .unwrap();
            let step = JobStep::new(1, "BackupDB", "master", "BACKUP DATABASE prod TO DISK='p.bak'");
            mgr.add_step(job.job_id, step).unwrap();

            let now = Utc::now();
            let sched = JobSchedule::interval("EveryHour", 3600, now).unwrap();
            mgr.add_schedule(job.job_id, sched).unwrap();
            mgr.enable_job(job.job_id, false).unwrap();
            mgr.create_operator("DBA", Some("dba@example.com".into())).unwrap();

            let alert = Alert {
                alert_id: Uuid::new_v4(),
                name: "Sev16Alert".into(),
                enabled: true,
                severity: Some(16),
                message_id: None,
                database_name: None,
                job_id: Some(job.job_id),
                operator_name: Some("DBA".into()),
                occurrence_count: 0,
                last_occurrence: None,
                ..Default::default()
            };
            mgr.create_alert(alert).unwrap();
            job.job_id
        };

        // Reopen from disk and verify full persistence
        let mut reopened = AgentManager::open(dir.clone()).unwrap();
        assert_eq!(reopened.list_jobs().len(), 1);
        let loaded = reopened.get_job(job_id).unwrap();
        assert_eq!(loaded.name, "NightlyBackup");
        assert!(!loaded.enabled);
        assert_eq!(loaded.steps.len(), 1);
        assert_eq!(loaded.schedules.len(), 1);
        assert_eq!(reopened.list_operators().len(), 1);
        assert_eq!(reopened.list_alerts().len(), 1);

        let triggered = reopened
            .trigger_matching_alerts(Some(16), None, Some("master"))
            .unwrap();
        assert_eq!(triggered.len(), 1);
        assert_eq!(triggered[0].occurrence_count, 1);

        reopened.delete_job(job_id).unwrap();
        assert!(reopened.list_jobs().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_job_sync_with_retries_and_step_branching() {
        let dir = temp_dir("retries");
        let mut mgr = AgentManager::open(dir.clone()).unwrap();
        let job = mgr
            .create_job("ETL_Pipeline", "Extract and load", "sa")
            .unwrap();

        let mut step1 = JobStep::new(1, "Extract", "staging", "EXEC dbo.sp_extract");
        step1.retry_attempts = 2;
        step1.retry_interval_secs = 0;
        step1.on_success = StepAction::GoToNextStep;
        step1.on_fail = StepAction::GoToStep(3);

        let mut step2 = JobStep::new(2, "Load", "warehouse", "EXEC dbo.sp_load");
        step2.on_success = StepAction::QuitWithSuccess;

        let step3 = JobStep::new(3, "CleanupOnFail", "staging", "EXEC dbo.sp_cleanup");

        mgr.add_step(job.job_id, step1).unwrap();
        mgr.add_step(job.job_id, step2).unwrap();
        mgr.add_step(job.job_id, step3).unwrap();

        let mut attempts = 0u32;
        let entries = mgr
            .run_job_sync(job.job_id, |db, cmd| {
                if cmd.contains("sp_extract") {
                    attempts += 1;
                    if attempts < 3 {
                        return Err(format!("transient failure #{} in {}", attempts, db));
                    }
                    return Ok("extracted 100 rows".into());
                }
                Ok(format!("ok on {}", db))
            })
            .unwrap();

        // Expect: step1 Retry, step1 Retry, step1 Succeeded, step2 Succeeded, job summary Succeeded
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].status, JobRunStatus::Retry);
        assert_eq!(entries[1].status, JobRunStatus::Retry);
        assert_eq!(entries[2].status, JobRunStatus::Succeeded);
        assert_eq!(entries[3].step_id, 2);
        assert_eq!(entries[3].status, JobRunStatus::Succeeded);
        assert_eq!(entries[4].step_id, 0);
        assert_eq!(entries[4].status, JobRunStatus::Succeeded);

        // Verify persisted history
        let history = mgr.get_history(Some(job.job_id));
        assert_eq!(history.len(), 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_execute_due_jobs_async_advances_schedule() {
        let dir = temp_dir("async_due");
        let mut mgr = AgentManager::open(dir.clone()).unwrap();
        let job = mgr
            .create_job("IndexMaint", "Rebuild fragmented indexes", "sa")
            .unwrap();
        let mut step = JobStep::new(1, "Rebuild", "master", "ALTER INDEX ALL REBUILD");
        step.retry_attempts = 1;
        step.retry_interval_secs = 0;
        mgr.add_step(job.job_id, step).unwrap();

        let now = Utc::now();
        let past = now - ChronoDuration::seconds(10);
        let sched = JobSchedule::interval("Every5Min", 300, past).unwrap();
        mgr.add_schedule(job.job_id, sched).unwrap();

        assert_eq!(mgr.due_jobs(now).len(), 1);

        let calls = Arc::new(AtomicU32::new(0));
        let calls_ref = Arc::clone(&calls);
        let entries = mgr
            .execute_due_jobs(now, move |db, cmd| {
                let c = Arc::clone(&calls_ref);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err(format!("lock timeout on {}", db))
                    } else {
                        Ok(format!("executed: {}", cmd))
                    }
                }
            })
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(entries.len(), 3); // Retry + Succeeded + Job summary
        assert_eq!(entries.last().unwrap().status, JobRunStatus::Succeeded);

        // Schedule must have advanced to now + 300s, so no longer due at `now`
        assert!(mgr.due_jobs(now).is_empty());
        let later = now + ChronoDuration::seconds(301);
        assert_eq!(mgr.due_jobs(later).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_daily_schedule_computation() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 14, 30, 0).unwrap();
        let sched_later_today = JobSchedule::daily("Evening", 22, 0, 0, now).unwrap();
        assert_eq!(
            sched_later_today.next_run_at,
            Some(Utc.with_ymd_and_hms(2026, 6, 15, 22, 0, 0).unwrap())
        );

        let sched_earlier_today = JobSchedule::daily("Morning", 6, 0, 0, now).unwrap();
        assert_eq!(
            sched_earlier_today.next_run_at,
            Some(Utc.with_ymd_and_hms(2026, 6, 16, 6, 0, 0).unwrap())
        );
    }

    #[test]
    fn test_fail_branching_loop_cancel_and_manual_history() {
        let mut mgr = AgentManager::in_memory();
        let job = mgr.create_job("BranchJob", "Tests on_fail branching", "sa").unwrap();
        assert!(mgr.create_job("branchjob", "dup", "sa").is_err());

        let mut s1 = JobStep::new(1, "FailStep", "master", "RAISERROR('boom', 16, 1)");
        s1.on_fail = StepAction::GoToStep(2);
        let mut s2 = JobStep::new(2, "FallbackStep", "master", "SELECT 'recovered'");
        s2.on_success = StepAction::QuitWithSuccess;
        mgr.add_step(job.job_id, s1).unwrap();
        mgr.add_step(job.job_id, s2).unwrap();

        let entries = mgr
            .run_job_sync(job.job_id, |_db, cmd| {
                if cmd.contains("RAISERROR") {
                    Err("boom".into())
                } else {
                    Ok("recovered".into())
                }
            })
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].status, JobRunStatus::Failed);
        assert_eq!(entries[1].step_id, 2);
        assert_eq!(entries[1].status, JobRunStatus::Succeeded);
        assert_eq!(entries[2].status, JobRunStatus::Succeeded);

        // Test loop protection -> JobRunStatus::Canceled
        let loop_job = mgr.create_job("LoopJob", "Infinite loop test", "sa").unwrap();
        let mut ls1 = JobStep::new(1, "Loop", "master", "SELECT 1");
        ls1.on_success = StepAction::GoToStep(1);
        mgr.add_step(loop_job.job_id, ls1).unwrap();
        let loop_entries = mgr.run_job_sync(loop_job.job_id, |_, _| Ok("ok".into())).unwrap();
        assert_eq!(loop_entries.last().unwrap().status, JobRunStatus::Canceled);

        // Test direct record_history API
        let custom = JobHistoryEntry {
            run_id: Uuid::new_v4(),
            job_id: job.job_id,
            step_id: 99,
            status: JobRunStatus::Canceled,
            message: "operator canceled".into(),
            started_at: Utc::now(),
            duration_ms: 5,
        };
        mgr.record_history(custom).unwrap();
        assert!(mgr
            .get_history(Some(job.job_id))
            .iter()
            .any(|h| h.step_id == 99 && h.status == JobRunStatus::Canceled));
    }

    fn named(n: &str, v: SqlValue) -> Param {
        (Some(format!("@{}", n)), v, false)
    }
    fn s(v: &str) -> SqlValue {
        SqlValue::String(v.into())
    }

    #[test]
    fn sessao_encerrada_interrompe_a_pausa_entre_tentativas() {
        let mut m = AgentManager::in_memory();
        let id = m.create_job("J", "", "sa").unwrap().job_id;
        let mut step = JobStep::new(1, "um", "master", "boom");
        (step.retry_attempts, step.retry_interval_secs) = (3, 600);
        m.add_step(id, step).unwrap();
        let encerrada = std::cell::Cell::new(false);
        let inicio = Instant::now();
        let entries = execute_job(m.get_job(id).unwrap(), "User sa", |_, _| { encerrada.set(true); Err("boom".into()) }, || encerrada.get());
        assert!(inicio.elapsed() < Duration::from_secs(5));
        assert_eq!(entries.iter().map(|e| (e.step_id, e.status)).collect::<Vec<_>>(), [(1, JobRunStatus::Retry), (0, JobRunStatus::Canceled)]);
    }

    #[test]
    fn test_agt_tsql_procs_tables_and_runner() {
        let mut m = AgentManager::in_memory();
        let o = m.call_proc("sp_add_job", &[named("job_name", s("J1")), named("job_id", SqlValue::Null)], "sa").unwrap();
        assert!(matches!(o.outputs[0].1, SqlValue::Guid(_)));
        assert!(m.call_proc("sp_add_job", &[named("job_name", s("j1"))], "sa").is_err());
        m.call_proc("sp_add_jobstep", &[named("job_name", s("J1")), named("step_name", s("a")), named("command", s("SELECT 1")), named("database_name", s("db1")), named("on_success_action", SqlValue::I32(3))], "sa").unwrap();
        m.call_proc("sp_add_jobstep", &[named("job_name", s("J1")), named("step_name", s("b")), named("command", s("boom"))], "sa").unwrap();
        m.call_proc("sp_add_jobserver", &[named("job_name", s("J1"))], "sa").unwrap();
        // positional job name + typed columns even when empty
        assert!(m.call_proc("sp_start_job", &[(None, s("J1"), false)], "sa").unwrap().start_job.is_some());
        assert!(m.call_proc("sp_start_job", &[(None, s("zzz"), false)], "sa").is_err());
        let t = m.msdb_table("sysjobs").unwrap();
        assert_eq!(t.cols[3], ("enabled".to_string(), SqlType::TinyInt));
        assert_eq!(t.cols[0].1, SqlType::UniqueIdentifier);
        assert_eq!(t.rows.len(), 1);
        assert_eq!(m.msdb_table("sysalerts").unwrap().rows.len(), 0);
        assert_eq!(m.msdb_table("sysjobhistory").unwrap().cols[7].1, SqlType::Int);

        let job = m.get_job_by_name("J1").unwrap().clone();
        let entries = execute_job(&job, "User sa", |db, cmd| if cmd == "boom" { Err("syntax".into()) } else { Ok(format!("ran in {}", db)) }, || false);
        assert_eq!(entries.iter().map(|e| (e.step_id, e.status)).collect::<Vec<_>>(), vec![(1, JobRunStatus::Succeeded), (2, JobRunStatus::Failed), (0, JobRunStatus::Failed)]);
        m.record_run(job.job_id, entries).unwrap();
        let h = m.msdb_table("sysjobhistory").unwrap();
        assert_eq!(h.rows.len(), 3);
        assert_eq!(h.rows[2][7], SqlValue::I32(0));
        assert!(m.msdb_table("sysjobservers").unwrap().rows.len() == 1);
        let st = m.msdb_table("sysjobsteps").unwrap();
        assert_eq!(st.rows[0][19], SqlValue::I32(1)); // last_run_outcome step 1
        assert_eq!(st.rows[1][19], SqlValue::I32(0));

        // non-TSQL subsystem fails with a clear message
        let mut j2 = job.clone();
        j2.steps[0].subsystem = "CmdExec".into();
        let e2 = execute_job(&j2, "User sa", |_, _| Ok("x".into()), || false);
        assert!(e2[0].message.contains("not supported"));
    }

    #[test]
    fn test_agt_schedules_operators_alerts() {
        let mut m = AgentManager::in_memory();
        m.call_proc("sp_add_job", &[named("job_name", s("J"))], "sa").unwrap();
        let o = m.call_proc("sp_add_schedule", &[named("schedule_name", s("S")), named("freq_type", SqlValue::I32(4)), named("freq_interval", SqlValue::I32(1)), named("freq_subday_type", SqlValue::I32(4)), named("freq_subday_interval", SqlValue::I32(15))], "sa").unwrap();
        assert_eq!(o.outputs[0].1, SqlValue::I32(1));
        m.call_proc("sp_attach_schedule", &[named("job_name", s("J")), named("schedule_name", s("S"))], "sa").unwrap();
        assert!(m.call_proc("sp_attach_schedule", &[named("job_name", s("J")), named("schedule_name", s("S"))], "sa").is_err());
        assert!(m.call_proc("sp_delete_schedule", &[named("schedule_name", s("S"))], "sa").is_err());
        let js = m.msdb_table("sysjobschedules").unwrap();
        assert_eq!(js.rows.len(), 1);
        assert!(m.get_job_by_name("J").unwrap().schedules[0].next_run_at.is_some());
        m.call_proc("sp_detach_schedule", &[named("job_name", s("J")), named("schedule_name", s("S"))], "sa").unwrap();
        m.call_proc("sp_delete_schedule", &[named("schedule_name", s("S"))], "sa").unwrap();
        assert_eq!(m.msdb_table("sysschedules").unwrap().rows.len(), 0);

        m.call_proc("sp_add_operator", &[named("name", s("dba")), named("email_address", s("a@b"))], "sa").unwrap();
        assert!(m.call_proc("sp_add_alert", &[named("name", s("a1")), named("severity", SqlValue::I32(19))], "sa").is_ok());
        assert!(m.call_proc("sp_add_alert", &[named("name", s("a2"))], "sa").is_err());
        m.call_proc("sp_add_notification", &[named("alert_name", s("a1")), named("operator_name", s("dba")), named("notification_method", SqlValue::I32(1))], "sa").unwrap();
        assert_eq!(m.msdb_table("sysnotifications").unwrap().rows.len(), 1);
        m.call_proc("sp_add_category", &[named("class", s("JOB")), named("type", s("LOCAL")), named("name", s("c1"))], "sa").unwrap();
        assert!(m.msdb_table("syscategories").unwrap().rows.iter().any(|r| r[3] == s("c1")));
        m.call_proc("sp_delete_alert", &[named("name", s("a1"))], "sa").unwrap();
        assert_eq!(m.msdb_table("sysnotifications").unwrap().rows.len(), 0);
        assert!(m.call_proc("sp_nope", &[], "sa").is_err());
    }

    #[tokio::test]
    async fn test_once_schedule_disables_after_run() {
        let mut mgr = AgentManager::in_memory();
        let job = mgr.create_job("OneShot", "Runs once", "sa").unwrap();
        mgr.add_step(job.job_id, JobStep::new(1, "Run", "master", "SELECT 1"))
            .unwrap();
        let now = Utc::now();
        mgr.add_schedule(
            job.job_id,
            JobSchedule::once("RunOnce", now - ChronoDuration::seconds(1)),
        )
        .unwrap();

        let entries = mgr
            .execute_due_jobs(now, |_, _| async { Ok("done".into()) })
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        let updated = mgr.get_job(job.job_id).unwrap();
        assert!(!updated.schedules[0].enabled);
        assert!(updated.schedules[0].next_run_at.is_none());
        assert!(mgr.due_jobs(now + ChronoDuration::days(1)).is_empty());
    }
}
