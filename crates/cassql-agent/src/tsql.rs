//! T-SQL surface of the SQL Server Agent: `msdb.dbo.sys*` tables, `msdb.dbo.sp_*` procedures and
//! `xp_sqlagent_*` / `xp_servicecontrol`. Pure data (no dependency on the executor): the executor
//! converts `AgentTable` into a result set and runs `ProcOut::start_job` outside the agent lock.
use super::*;
use cassql_types::{guid_swap, SqlType, SqlValue};

pub type Param = (Option<String>, SqlValue, bool);

#[derive(Debug, Clone, Default)]
pub struct AgentTable {
    pub cols: Vec<(String, SqlType)>,
    pub rows: Vec<Vec<SqlValue>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProcOut {
    pub tables: Vec<AgentTable>,
    pub outputs: Vec<(String, SqlValue)>,
    pub messages: Vec<String>,
    /// Set by `sp_start_job`: the caller runs the job (outside the agent lock) and calls `finish_job_run`.
    pub start_job: Option<Uuid>,
    pub status: i32,
}

fn ty(c: char) -> SqlType {
    match c {
        't' => SqlType::TinyInt,
        's' => SqlType::NVarChar { max: Some(128) },
        'q' => SqlType::NVarChar { max: Some(512) },
        'm' => SqlType::NVarChar { max: Some(4000) },
        'n' => SqlType::NVarChar { max: None },
        'g' => SqlType::UniqueIdentifier,
        'd' => SqlType::DateTime,
        'b' => SqlType::Bit,
        'v' => SqlType::VarBinary { max: Some(85) },
        'l' => SqlType::BigInt,
        _ => SqlType::Int,
    }
}

/// Compact column spec: `name:code,...` (codes: i int, t tinyint, s sysname, q nvarchar(512), m nvarchar(4000),
/// n nvarchar(max), g guid, d datetime, b bit, v varbinary(85), l bigint).
fn tbl(spec: &str, rows: Vec<Vec<SqlValue>>) -> AgentTable {
    let cols = spec
        .split(',')
        .map(|c| {
            let (n, t) = c.split_once(':').unwrap_or((c, "i"));
            (n.trim().to_string(), ty(t.chars().next().unwrap_or('i')))
        })
        .collect();
    AgentTable { cols, rows }
}

fn vi(v: i32) -> SqlValue {
    SqlValue::I32(v)
}
fn vt(v: i32) -> SqlValue {
    SqlValue::I8(v as u8 as i8)
}
fn vs(v: &str) -> SqlValue {
    SqlValue::String(v.to_string())
}
fn vo(v: &Option<String>) -> SqlValue {
    v.as_ref().map(|x| SqlValue::String(x.clone())).unwrap_or(SqlValue::Null)
}
fn vg(v: Uuid) -> SqlValue {
    SqlValue::Guid(*v.as_bytes())
}
fn vd(t: DateTime<Utc>) -> SqlValue {
    let time = if det::is_active() { t.naive_utc() } else { t.with_timezone(&chrono::Local).naive_local() };
    SqlValue::datetime_micros(time.and_utc().timestamp_micros())
}
fn vdo(t: Option<DateTime<Utc>>) -> SqlValue {
    t.map(vd).unwrap_or(SqlValue::Null)
}
fn ymd(t: DateTime<Utc>) -> i32 {
    let l = if det::is_active() { t.naive_utc() } else { t.with_timezone(&chrono::Local).naive_local() };
    l.year() * 10000 + l.month() as i32 * 100 + l.day() as i32
}
fn hms(t: DateTime<Utc>) -> i32 {
    let l = if det::is_active() { t.naive_utc() } else { t.with_timezone(&chrono::Local).naive_local() };
    l.hour() as i32 * 10000 + l.minute() as i32 * 100 + l.second() as i32
}
fn dur_hms(ms: u64) -> i32 {
    let s = (ms / 1000) as i32;
    (s / 3600) * 10000 + ((s / 60) % 60) * 100 + s % 60
}
fn outcome(s: JobRunStatus) -> i32 {
    match s {
        JobRunStatus::Failed => 0,
        JobRunStatus::Succeeded => 1,
        JobRunStatus::Retry => 2,
        JobRunStatus::Canceled => 3,
    }
}
fn act(a: StepAction) -> (i32, i32) {
    match a {
        StepAction::QuitWithSuccess => (1, 0),
        StepAction::QuitWithFailure => (2, 0),
        StepAction::GoToNextStep => (3, 0),
        StepAction::GoToStep(n) => (4, n as i32),
    }
}
fn mk_act(a: i64, step: i64, default: StepAction) -> StepAction {
    match a {
        1 => StepAction::QuitWithSuccess,
        2 => StepAction::QuitWithFailure,
        3 => StepAction::GoToNextStep,
        4 => StepAction::GoToStep(step.max(1) as u32),
        _ => default,
    }
}
fn sql_err(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql { number, message: message.into() }
}

/// Named/positional access to RPC / EXEC arguments (names come with or without '@').
struct P<'a>(&'a [Param]);

impl<'a> P<'a> {
    fn get(&self, name: &str, pos: usize) -> Option<&'a SqlValue> {
        let hit = self.0.iter().find(|(n, _, _)| {
            n.as_deref().map(|s| s.trim_start_matches('@').eq_ignore_ascii_case(name)).unwrap_or(false)
        });
        if let Some((_, v, _)) = hit {
            return Some(v).filter(|v| !v.is_null());
        }
        self.0.get(pos).filter(|(n, _, _)| n.is_none()).map(|(_, v, _)| v).filter(|v| !v.is_null())
    }
    /// Named only (positions of rarely used parameters are not honoured).
    fn named(&self, name: &str) -> Option<&'a SqlValue> {
        self.get(name, usize::MAX)
    }
    fn s(&self, name: &str, pos: usize) -> Option<String> {
        self.get(name, pos).map(|v| v.to_string_repr().trim_end().to_string())
    }
    fn i(&self, name: &str, pos: usize) -> Option<i64> {
        self.get(name, pos).and_then(|v| v.to_i64().ok())
    }
    fn out_name(&self, name: &str, pos: usize) -> String {
        self.0
            .iter()
            .enumerate()
            .find_map(|(i, (n, _, o))| match n {
                Some(s) if *o && s.trim_start_matches('@').eq_ignore_ascii_case(name) => Some(s.clone()),
                None if *o && i == pos => Some(format!("@{}", name)),
                _ => None,
            })
            .unwrap_or_else(|| format!("@{}", name))
    }
    fn guid(&self, name: &str, pos: usize) -> Option<Uuid> {
        self.get(name, pos).and_then(val_guid)
    }
}

fn val_guid(v: &SqlValue) -> Option<Uuid> {
    match v {
        SqlValue::Guid(g) => Some(Uuid::from_bytes(*g)),
        SqlValue::Bytes(b) if b.len() == 16 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(b);
            Some(Uuid::from_bytes(guid_swap(a)))
        }
        SqlValue::String(s) => Uuid::parse_str(s.trim().trim_matches(|c| c == '{' || c == '}')).ok(),
        _ => None,
    }
}

fn today_ymd() -> i32 {
    ymd(det::now_utc())
}

const BUILTIN_CATEGORIES: &[(i32, i32, &str)] = &[
    (0, 1, "[Uncategorized (Local)]"),
    (3, 1, "Database Maintenance"),
    (5, 1, "Full-Text"),
    (8, 1, "Data Collector"),
    (98, 2, "[Uncategorized]"),
    (99, 3, "[Uncategorized]"),
];

impl AgentManager {
    /// Aplica a configuração em memória e só publica após validar o resultado inteiro.
    pub fn call_raft_proc(
        &mut self, name: &str, params: &[Param], login: &str, principal_id: i32,
        validate_step: impl Fn(&str) -> CasResult<()>,
    ) -> CasResult<ProcOut> {
        let p = P(params);
        if name == "sp_help_jobhistory" {
            let mut params = p.0.to_vec();
            params.push((Some("mode".into()), SqlValue::String("FULL".into()), false));
            return self.call_proc(name, &params, login);
        }
        let mut staged = Self {
            data_dir: None,
            store: self.store.clone(),
            invoker: self.invoker.clone(),
            saved: self.saved.clone(),
        };
        let job = match name {
            "sp_add_job" | "sp_add_schedule" | "sp_update_schedule" => None,
            "sp_update_job" | "sp_add_jobstep" | "sp_update_jobstep" | "sp_add_jobschedule" | "sp_attach_schedule" | "sp_start_job" => {
                let id = self.find_job(&p)?;
                if !self.store.raft_owners.contains_key(&id) || self.store.raft_runs.contains_key(&id) && name != "sp_start_job" {
                    return Err(raft_agent_error("Job legado ou em execução não pode ser alterado."));
                }
                Some(id)
            }
            _ => return Err(raft_agent_error("Procedimento fora do subconjunto do Agent Raft.")),
        };
        let schedule = if name == "sp_update_schedule" {
            let no = self.find_schedule_no(&p)?;
            if self.store.schedules.iter().any(|item| item.schedule_no == no && item.kind != ScheduleKind::SpecUtc)
                || self.store.jobs.values().any(|job| self.store.raft_runs.contains_key(&job.job_id)
                    && job.schedules.iter().any(|item| item.schedule_no == no))
            {
                return Err(raft_agent_error("Agenda legada ou vinculada a job em execução."));
            }
            Some(no)
        } else { None };
        if name == "sp_attach_schedule" {
            let no = self.find_schedule_no(&p)?;
            if !self.store.schedules.iter().any(|item| item.schedule_no == no && item.kind == ScheduleKind::SpecUtc) {
                return Err(raft_agent_error("Agenda legada não pode ser vinculada a job Raft."));
            }
        }
        let out = staged.call_proc(name, params, login)?;
        if name == "sp_start_job" { return Ok(out); }
        if name == "sp_add_job" {
            let job = staged.get_job_by_name(&p.s("job_name", 0).unwrap_or_default()).ok_or_else(invalid_raft_cursor)?;
            staged.store.raft_owners.insert(job.job_id, principal_id);
        }
        if let Some(id) = job {
            let job = staged.store.jobs.get(&id).ok_or_else(invalid_raft_cursor)?;
            let mut names = std::collections::BTreeSet::new();
            for step in &job.steps {
                if !step.subsystem.eq_ignore_ascii_case("TSQL") || !step.database.eq_ignore_ascii_case("master")
                    || step.retry_attempts != 0 || step.retry_interval_secs != 0 || step.server.is_some()
                    || step.database_user_name.is_some() || step.output_file_name.is_some() || step.additional_parameters.is_some()
                    || !matches!(step.on_success, StepAction::QuitWithSuccess | StepAction::GoToNextStep)
                    || step.on_fail != StepAction::QuitWithFailure || !names.insert(step.step_name.to_ascii_lowercase())
                {
                    return Err(raft_agent_error("Passo fora do subconjunto T-SQL do Agent Raft."));
                }
                validate_step(&step.command)?;
            }
        }
        if matches!(name, "sp_add_schedule" | "sp_add_jobschedule" | "sp_update_schedule") {
            let target = schedule.or_else(|| staged.store.schedules.last().map(|item| item.schedule_no));
            let item = staged.store.schedules.iter().find(|item| Some(item.schedule_no) == target).ok_or_else(invalid_raft_cursor)?;
            let spec = &item.spec;
            let valid_time = |value: i32| (0..=235959).contains(&value) && value % 100 < 60 && value / 100 % 100 < 60;
            if !matches!(spec.freq_type, 1 | 4 | 8 | 16) || !matches!(spec.freq_subday_type, 0 | 1 | 2 | 4 | 8)
                || (matches!(spec.freq_subday_type, 2 | 4 | 8) && spec.freq_subday_interval <= 0)
                || ymd_to_date(spec.active_start_date).is_none() || ymd_to_date(spec.active_end_date).is_none()
                || spec.active_start_date > spec.active_end_date || !valid_time(spec.active_start_time)
                || !valid_time(spec.active_end_time) || spec.active_start_time > spec.active_end_time
                || staged.store.schedules.iter().any(|other| other.schedule_no != item.schedule_no && other.name.eq_ignore_ascii_case(&item.name))
            {
                return Err(raft_agent_error("Agenda fora do calendário UTC suportado pelo Agent Raft."));
            }
        }
        staged.data_dir = self.data_dir.clone();
        staged.persist()?;
        self.store = staged.store;
        self.saved = staged.saved;
        Ok(out)
    }

    // ---------------------------------------------------------------- lookups
    fn all_categories(&self) -> Vec<(i32, i32, i32, String)> {
        let mut v: Vec<(i32, i32, i32, String)> =
            BUILTIN_CATEGORIES.iter().map(|(i, c, n)| (*i, *c, 1, n.to_string())).collect();
        v.extend(self.store.categories.iter().map(|c| (c.id, c.class, c.ctype, c.name.clone())));
        v
    }

    fn category_id(&self, class: i32, name: &str) -> i32 {
        self.all_categories()
            .into_iter()
            .find(|(_, c, _, n)| *c == class && n.eq_ignore_ascii_case(name))
            .map(|(i, ..)| i)
            .unwrap_or(match class {
                2 => 98,
                3 => 99,
                _ => 0,
            })
    }

    fn category_name(&self, class: i32, id: i32) -> Option<String> {
        self.all_categories().into_iter().find(|(i, c, ..)| *i == id && *c == class).map(|(.., n)| n)
    }

    fn op_no(&self, name: &Option<String>) -> i32 {
        name.as_deref()
            .and_then(|n| self.store.operators.values().find(|o| o.name.eq_ignore_ascii_case(n)))
            .map(|o| o.no)
            .unwrap_or(0)
    }

    fn last_run(&self, job_id: Uuid) -> Option<&JobHistoryEntry> {
        self.store.history.iter().rev().find(|h| h.job_id == job_id && h.step_id == 0)
    }

    fn next_run(&self, j: &Job) -> Option<(i32, DateTime<Utc>)> {
        j.schedules.iter().filter(|s| s.enabled).filter_map(|s| s.next_run_at.map(|t| (s.schedule_no, t))).min_by_key(|(_, t)| *t)
    }

    fn step_last(&self, job_id: Uuid, step_id: u32) -> (i32, i32, i32, i32) {
        match self.store.history.iter().rev().find(|h| h.job_id == job_id && h.step_id == step_id) {
            Some(h) => (outcome(h.status), dur_hms(h.duration_ms), ymd(h.started_at), hms(h.started_at)),
            None => (5, 0, 0, 0),
        }
    }

    fn find_job(&self, p: &P) -> CasResult<Uuid> {
        // First unnamed argument (`EXEC sp_start_job N'job'` / `EXEC sp_delete_job @guid`) identifies the job.
        let pos0 = p.0.first().filter(|(n, v, _)| n.is_none() && !v.is_null()).map(|(_, v, _)| v);
        if let Some(v) = pos0 {
            if let SqlValue::Guid(_) | SqlValue::Bytes(_) = v {
                if let Some(id) = val_guid(v).filter(|i| self.store.jobs.contains_key(i)) {
                    return Ok(id);
                }
            } else if let Some(j) = self.get_job_by_name(v.to_string_repr().trim_end()) {
                return Ok(j.job_id);
            } else if let Some(j) = val_guid(v).and_then(|i| self.store.jobs.get(&i)) {
                return Ok(j.job_id);
            } else {
                return Err(sql_err(14262, format!("The specified @job_name ('{}') does not exist.", v.to_string_repr())));
            }
        }
        if let Some(id) = p.guid("job_id", usize::MAX) {
            return self
                .store
                .jobs
                .contains_key(&id)
                .then_some(id)
                .ok_or_else(|| sql_err(14262, format!("The specified @job_id ('{}') does not exist.", id.to_string().to_uppercase())));
        }
        let name = p.s("job_name", usize::MAX).ok_or_else(|| {
            sql_err(14294, "Supply either @job_id or @job_name to identify the job.")
        })?;
        self.get_job_by_name(&name)
            .map(|j| j.job_id)
            .ok_or_else(|| sql_err(14262, format!("The specified @job_name ('{}') does not exist.", name)))
    }

    fn find_schedule_no(&self, p: &P) -> CasResult<i32> {
        if let Some(n) = p.i("schedule_id", usize::MAX) {
            return self
                .store
                .schedules
                .iter()
                .any(|s| s.schedule_no == n as i32)
                .then_some(n as i32)
                .ok_or_else(|| sql_err(14262, format!("The specified @schedule_id ('{}') does not exist.", n)));
        }
        let name = p
            .s("schedule_name", usize::MAX)
            .or_else(|| p.s("name", usize::MAX))
            .ok_or_else(|| sql_err(14273, "Supply either @schedule_id or @schedule_name to identify the schedule."))?;
        self.store
            .schedules
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(&name))
            .map(|s| s.schedule_no)
            .ok_or_else(|| sql_err(14262, format!("The specified @schedule_name ('{}') does not exist.", name)))
    }

    // ---------------------------------------------------------------- tables / views
    pub fn is_msdb_table(name: &str) -> bool {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "sysjobs" | "sysjobs_view" | "sysjobsteps" | "sysjobschedules" | "sysschedules" | "sysjobhistory"
                | "sysjobservers" | "sysjobactivity" | "sysoperators" | "sysalerts" | "syscategories"
                | "sysnotifications" | "sysproxies" | "syssessions" | "sysjobstepslogs"
        )
    }

    /// Typed rows of an `msdb.dbo.sys*` agent table (None = not an agent table).
    pub fn msdb_table(&self, name: &str) -> Option<AgentTable> {
        Some(match name.to_ascii_lowercase().as_str() {
            "sysjobs" => self.t_jobs(false),
            "sysjobs_view" => self.t_jobs(true),
            "sysjobsteps" => self.t_steps(),
            "sysjobschedules" => self.t_jobschedules(),
            "sysschedules" => self.t_schedules(),
            "sysjobhistory" => self.t_history(),
            "sysjobservers" => self.t_jobservers(),
            "sysjobactivity" => self.t_activity(),
            "sysoperators" => self.t_operators(),
            "sysalerts" => self.t_alerts(),
            "syscategories" => self.t_categories(),
            "sysnotifications" => self.t_notifications(),
            "sysproxies" => tbl("proxy_id:i,name:s,credential_id:i,enabled:t,description:q,user_sid:v,credential_identity_exists:i", vec![]),
            "syssessions" => {
                static START: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();
                tbl("session_id:i,agent_start_date:d", vec![vec![vi(1), vd(*START.get_or_init(Utc::now))]])
            }
            "sysjobstepslogs" => tbl("log_id:i,log_text:n,date_created:d,date_modified:d,log_size:l,step_uid:g", vec![]),
            _ => return None,
        })
    }

    fn t_jobs(&self, view: bool) -> AgentTable {
        let rows = self
            .list_jobs()
            .iter()
            .map(|j| {
                let mut r = vec![
                    vg(j.job_id), vi(0), vs(&j.name), vt(j.enabled as i32), vs(&j.description), vi(j.start_step_id),
                    vi(self.category_id(1, &j.category)), SqlValue::Bytes(vec![1]), vi(j.notify_level_eventlog),
                    vi(j.notify_level_email), vi(j.notify_level_netsend), vi(j.notify_level_page),
                    vi(self.op_no(&j.notify_email_operator)), vi(self.op_no(&j.notify_netsend_operator)),
                    vi(self.op_no(&j.notify_page_operator)), vi(j.delete_level), vd(j.created_at), vd(j.modified_at),
                    vi(j.version_number),
                ];
                if view {
                    r.push(vs(""));
                    r.push(SqlValue::Bool(false));
                }
                r
            })
            .collect();
        let base = "job_id:g,originating_server_id:i,name:s,enabled:t,description:q,start_step_id:i,category_id:i,owner_sid:v,notify_level_eventlog:i,notify_level_email:i,notify_level_netsend:i,notify_level_page:i,notify_email_operator_id:i,notify_netsend_operator_id:i,notify_page_operator_id:i,delete_level:i,date_created:d,date_modified:d,version_number:i";
        tbl(&if view { format!("{base},originating_server:s,master_server:b") } else { base.to_string() }, rows)
    }

    fn step_row(&self, j: &Job, s: &JobStep) -> Vec<SqlValue> {
        let (sa, ss) = act(s.on_success);
        let (fa, fs) = act(s.on_fail);
        let (lo, ld, ldate, ltime) = self.step_last(j.job_id, s.step_id);
        vec![
            vg(j.job_id), vi(s.step_id as i32), vs(&s.step_name), vs(&s.subsystem), vs(&s.command), vi(s.flags),
            vo(&s.additional_parameters), vi(s.cmdexec_success_code), vt(sa), vi(ss), vt(fa), vi(fs), vo(&s.server),
            vs(&s.database), vo(&s.database_user_name), vi(s.retry_attempts as i32),
            vi((s.retry_interval_secs / 60) as i32), vi(s.os_run_priority), vo(&s.output_file_name), vi(lo), vi(ld),
            vi(0), vi(ldate), vi(ltime), vi(0),
        ]
    }

    fn t_steps(&self) -> AgentTable {
        let rows = self.list_jobs().iter().flat_map(|j| j.steps.iter().map(|s| self.step_row(j, s)).collect::<Vec<_>>()).collect();
        tbl("job_id:g,step_id:i,step_name:s,subsystem:s,command:n,flags:i,additional_parameters:n,cmdexec_success_code:i,on_success_action:t,on_success_step_id:i,on_fail_action:t,on_fail_step_id:i,server:s,database_name:s,database_user_name:s,retry_attempts:i,retry_interval:i,os_run_priority:i,output_file_name:q,last_run_outcome:i,last_run_duration:i,last_run_retries:i,last_run_date:i,last_run_time:i,proxy_id:i", rows)
    }

    fn t_jobschedules(&self) -> AgentTable {
        let rows = self
            .list_jobs()
            .iter()
            .flat_map(|j| {
                j.schedules
                    .iter()
                    .map(|s| {
                        let n = s.next_run_at.filter(|_| s.enabled);
                        vec![vi(s.schedule_no), vg(j.job_id), vi(n.map(ymd).unwrap_or(0)), vi(n.map(hms).unwrap_or(0))]
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        tbl("schedule_id:i,job_id:g,next_run_date:i,next_run_time:i", rows)
    }

    fn sched_row(s: &JobSchedule) -> Vec<SqlValue> {
        let p = &s.spec;
        vec![
            vi(s.schedule_no), vg(s.schedule_id), vi(s.enabled as i32), vi(p.freq_type), vi(p.freq_interval),
            vi(p.freq_subday_type), vi(p.freq_subday_interval), vi(p.freq_relative_interval),
            vi(p.freq_recurrence_factor), vi(p.active_start_date), vi(p.active_end_date), vi(p.active_start_time),
            vi(p.active_end_time),
        ]
    }

    fn t_schedules(&self) -> AgentTable {
        let rows = self
            .store
            .schedules
            .iter()
            .map(|s| {
                let b = Self::sched_row(s);
                let mut r = vec![b[0].clone(), b[1].clone(), vi(0), vs(&s.name), SqlValue::Bytes(vec![1])];
                r.extend(b[2..].iter().cloned());
                r.extend([vd(s.created_at), vd(s.modified_at), vi(1)]);
                r
            })
            .collect();
        tbl("schedule_id:i,schedule_uid:g,originating_server_id:i,name:s,owner_sid:v,enabled:i,freq_type:i,freq_interval:i,freq_subday_type:i,freq_subday_interval:i,freq_relative_interval:i,freq_recurrence_factor:i,active_start_date:i,active_end_date:i,active_start_time:i,active_end_time:i,date_created:d,date_modified:d,version_number:i", rows)
    }

    fn step_name(&self, job_id: Uuid, step_id: u32) -> String {
        if step_id == 0 {
            return "(Job outcome)".into();
        }
        self.store.jobs.get(&job_id).and_then(|j| j.steps.iter().find(|s| s.step_id == step_id)).map(|s| s.step_name.clone()).unwrap_or_default()
    }

    fn hist_row(&self, idx: usize, h: &JobHistoryEntry) -> Vec<SqlValue> {
        vec![
            vi(self.store.purged as i32 + idx as i32 + 1), vg(h.job_id), vi(h.step_id as i32),
            vs(&self.step_name(h.job_id, h.step_id)), vi(0), vi(0), vs(&h.message), vi(outcome(h.status)),
            vi(ymd(h.started_at)), vi(hms(h.started_at)), vi(dur_hms(h.duration_ms)), vi(0), vi(0), vi(0),
            vi(0), vs(""),
        ]
    }

    fn t_history(&self) -> AgentTable {
        let rows = self.store.history.iter().enumerate().map(|(i, h)| self.hist_row(i, h)).collect();
        tbl("instance_id:i,job_id:g,step_id:i,step_name:s,sql_message_id:i,sql_severity:i,message:m,run_status:i,run_date:i,run_time:i,run_duration:i,operator_id_emailed:i,operator_id_netsent:i,operator_id_paged:i,retries_attempted:i,server:s", rows)
    }

    fn t_jobservers(&self) -> AgentTable {
        let rows = self
            .list_jobs()
            .iter()
            .filter(|j| j.server_attached)
            .map(|j| {
                let l = self.last_run(j.job_id);
                vec![
                    vg(j.job_id), vi(0), vt(l.map(|h| outcome(h.status)).unwrap_or(5)),
                    l.map(|h| vs(&h.message)).unwrap_or(SqlValue::Null), vi(l.map(|h| ymd(h.started_at)).unwrap_or(0)),
                    vi(l.map(|h| hms(h.started_at)).unwrap_or(0)), vi(l.map(|h| dur_hms(h.duration_ms)).unwrap_or(0)),
                ]
            })
            .collect();
        tbl("job_id:g,server_id:i,last_run_outcome:t,last_outcome_message:q,last_run_date:i,last_run_time:i,last_run_duration:i", rows)
    }

    fn t_activity(&self) -> AgentTable {
        let rows = self
            .list_jobs()
            .iter()
            .map(|j| {
                let l = self.last_run(j.job_id);
                vec![
                    vi(1), vg(j.job_id), SqlValue::Null, SqlValue::Null, SqlValue::Null,
                    l.map(|h| vd(h.started_at)).unwrap_or(SqlValue::Null), SqlValue::Null, SqlValue::Null,
                    l.map(|h| vd(h.started_at + ChronoDuration::milliseconds(h.duration_ms as i64))).unwrap_or(SqlValue::Null),
                    SqlValue::Null, vdo(self.next_run(j).map(|(_, t)| t)),
                ]
            })
            .collect();
        tbl("session_id:i,job_id:g,run_requested_date:d,run_requested_source:s,queued_date:d,start_execution_date:d,last_executed_step_id:i,last_executed_step_date:d,stop_execution_date:d,job_history_id:i,next_scheduled_run_date:d", rows)
    }

    fn op_row(&self, o: &Operator) -> Vec<SqlValue> {
        let pt = |i: usize, d: i32| vi(o.pager_times.get(i).copied().unwrap_or(d));
        vec![
            vi(o.no), vs(&o.name), vt(o.enabled as i32), vo(&o.email_address), vi(0), vi(0), vo(&o.pager_address),
            vi(0), vi(0), pt(0, 80000), pt(1, 180000), pt(2, 80000), pt(3, 180000), pt(4, 80000), pt(5, 180000),
            vt(o.pager_days), vo(&o.netsend_address), vi(0), vi(0),
        ]
    }

    fn t_operators(&self) -> AgentTable {
        let rows = self
            .list_operators()
            .iter()
            .map(|o| {
                let mut r = self.op_row(o);
                r.push(vi(o.category_name.as_deref().map(|n| self.category_id(3, n)).unwrap_or(99)));
                r
            })
            .collect();
        tbl("id:i,name:s,enabled:t,email_address:q,last_email_date:i,last_email_time:i,pager_address:q,last_pager_date:i,last_pager_time:i,weekday_pager_start_time:i,weekday_pager_end_time:i,saturday_pager_start_time:i,saturday_pager_end_time:i,sunday_pager_start_time:i,sunday_pager_end_time:i,pager_days:t,netsend_address:q,last_netsend_date:i,last_netsend_time:i,category_id:i", rows)
    }

    fn alert_row(&self, a: &Alert) -> Vec<SqlValue> {
        vec![
            vi(a.no), vs(&a.name), vs(""), vi(0), vi(0), vi(a.message_id.unwrap_or(0)), vi(a.severity.unwrap_or(0) as i32),
            vt(a.enabled as i32), vi(a.delay_between_responses), vi(a.last_occurrence.map(ymd).unwrap_or(0)),
            vi(a.last_occurrence.map(hms).unwrap_or(0)), vi(0), vi(0), vo(&a.notification_message),
            vt(a.include_event_description), vo(&a.database_name), vo(&a.event_description_keyword),
            vi(a.occurrence_count as i32), vi(0), vi(0), vg(a.job_id.unwrap_or(Uuid::nil())),
        ]
    }

    fn has_notification(&self, a: &Alert) -> i32 {
        self.store.notifications.iter().filter(|n| n.0.eq_ignore_ascii_case(&a.name)).fold(0, |m, n| m | n.2)
    }

    fn t_alerts(&self) -> AgentTable {
        let rows = self
            .list_alerts()
            .iter()
            .map(|a| {
                let mut r = self.alert_row(a);
                r.extend([
                    vi(self.has_notification(a)), vi(0), vo(&a.performance_condition),
                    vi(a.category_name.as_deref().map(|n| self.category_id(2, n)).unwrap_or(98)),
                ]);
                r
            })
            .collect();
        tbl("id:i,name:s,event_source:q,event_category_id:i,event_id:i,message_id:i,severity:i,enabled:t,delay_between_responses:i,last_occurrence_date:i,last_occurrence_time:i,last_response_date:i,last_response_time:i,notification_message:q,include_event_description:t,database_name:s,event_description_keyword:q,occurrence_count:i,count_reset_date:i,count_reset_time:i,job_id:g,has_notification:i,flags:i,performance_condition:q,category_id:i", rows)
    }

    fn t_categories(&self) -> AgentTable {
        let rows = self.all_categories().into_iter().map(|(i, c, t, n)| vec![vi(i), vi(c), vt(t), vs(&n)]).collect();
        tbl("category_id:i,category_class:i,category_type:t,name:s", rows)
    }

    fn t_notifications(&self) -> AgentTable {
        let rows = self
            .store
            .notifications
            .iter()
            .filter_map(|(a, o, m)| {
                let aid = self.store.alerts.values().find(|x| x.name.eq_ignore_ascii_case(a))?.no;
                let oid = self.store.operators.values().find(|x| x.name.eq_ignore_ascii_case(o))?.no;
                Some(vec![vi(aid), vi(oid), vt(*m)])
            })
            .collect();
        tbl("alert_id:i,operator_id:i,notification_method:t", rows)
    }

    // ---------------------------------------------------------------- procedures
    pub fn handles_proc(n: &str) -> bool {
        matches!(
            n,
            "sp_add_job" | "sp_update_job" | "sp_delete_job" | "sp_start_job" | "sp_stop_job" | "sp_add_jobstep"
                | "sp_update_jobstep" | "sp_delete_jobstep" | "sp_add_schedule" | "sp_update_schedule"
                | "sp_delete_schedule" | "sp_attach_schedule" | "sp_detach_schedule" | "sp_add_jobschedule"
                | "sp_delete_jobschedule" | "sp_update_jobschedule" | "sp_add_jobserver" | "sp_delete_jobserver"
                | "sp_help_job" | "sp_help_jobstep" | "sp_help_schedule" | "sp_help_jobhistory"
                | "sp_help_jobschedule" | "sp_help_jobserver" | "sp_add_operator" | "sp_update_operator"
                | "sp_delete_operator" | "sp_help_operator" | "sp_add_alert" | "sp_update_alert"
                | "sp_delete_alert" | "sp_help_alert" | "sp_add_notification" | "sp_update_notification"
                | "sp_delete_notification" | "sp_help_notification" | "sp_add_category" | "sp_delete_category"
                | "sp_update_category" | "sp_help_category" | "sp_purge_jobhistory" | "sp_verify_job_identifiers"
                | "sp_get_sqlagent_properties" | "sp_help_proxy" | "sp_help_jobactivity" | "sp_help_targetserver"
                | "xp_sqlagent_enum_jobs" | "xp_sqlagent_is_starting" | "xp_servicecontrol" | "xp_sqlagent_notify"
                | "xp_sqlagent_monitor" | "xp_sqlagent_param"
        )
    }

    fn register_schedule(&mut self, mut s: JobSchedule) -> JobSchedule {
        s.schedule_no = self.store.schedules.iter().map(|x| x.schedule_no).max().unwrap_or(0) + 1;
        self.store.schedules.push(s.clone());
        s
    }

    fn attach(&mut self, job: Uuid, no: i32) -> CasResult<()> {
        let mut c = self
            .store
            .schedules
            .iter()
            .find(|s| s.schedule_no == no)
            .cloned()
            .ok_or_else(|| sql_err(14262, format!("The specified @schedule_id ('{}') does not exist.", no)))?;
        c.next_run_at = c.compute_next_run(det::now_utc());
        let j = self.store.jobs.get_mut(&job).ok_or_else(|| sql_err(14262, "The specified job does not exist."))?;
        if j.schedules.iter().any(|s| s.schedule_no == no) {
            return Err(sql_err(14369, "The specified schedule is already attached to the job."));
        }
        j.schedules.push(c);
        j.modified_at = det::now_utc();
        Ok(())
    }

    fn drop_if_unused(&mut self, no: i32) {
        if !self.store.jobs.values().any(|j| j.schedules.iter().any(|s| s.schedule_no == no)) {
            self.store.schedules.retain(|s| s.schedule_no != no);
        }
    }

    pub fn call_proc(&mut self, name: &str, p: &[Param], login: &str) -> CasResult<ProcOut> {
        let result = self.call_proc_inner(name, p, login);
        if result.is_err() {
            self.store = self.saved.clone();
        }
        result
    }

    fn call_proc_inner(&mut self, name: &str, p: &[Param], login: &str) -> CasResult<ProcOut> {
        if name.starts_with("sp_add_") || name.starts_with("sp_update_") || name.starts_with("sp_delete_")
            || matches!(name, "sp_attach_schedule" | "sp_detach_schedule" | "sp_start_job" | "sp_stop_job" | "sp_purge_jobhistory")
        {
            det::ensure_writable()?;
        }
        self.invoker = format!("User {}", login);
        let p = &P(p);
        let mut o = ProcOut::default();
        let mut dirty = true;
        match name {
            "sp_add_job" => {
                let n = p.s("job_name", 0).ok_or_else(|| sql_err(14043, "Parameter '@job_name' cannot be NULL."))?;
                if self.get_job_by_name(&n).is_some() {
                    return Err(sql_err(14261, format!("The specified @job_name ('{}') already exists.", n)));
                }
                let cat = match p.s("category_name", 4) {
                    Some(c) => self
                        .all_categories()
                        .into_iter()
                        .find(|(_, k, _, x)| *k == 1 && x.eq_ignore_ascii_case(&c))
                        .map(|(.., x)| x)
                        .ok_or_else(|| sql_err(14262, format!("The specified @category_name ('{}') does not exist.", c)))?,
                    None => p.i("category_id", 5).and_then(|i| self.category_name(1, i as i32)).unwrap_or_else(|| "[Uncategorized (Local)]".into()),
                };
                let owner = p.s("owner_login_name", 6).unwrap_or_else(|| login.to_string());
                let id = self.create_job_in_memory(n, p.s("description", 2).unwrap_or_default(), owner)?.job_id;
                let j = self.store.jobs.get_mut(&id).unwrap();
                j.enabled = p.i("enabled", 1).unwrap_or(1) != 0;
                j.category = cat;
                j.start_step_id = p.i("start_step_id", 3).unwrap_or(1) as i32;
                j.notify_level_eventlog = p.i("notify_level_eventlog", 7).unwrap_or(2) as i32;
                j.notify_level_email = p.i("notify_level_email", 8).unwrap_or(0) as i32;
                j.notify_level_netsend = p.i("notify_level_netsend", 9).unwrap_or(0) as i32;
                j.notify_level_page = p.i("notify_level_page", 10).unwrap_or(0) as i32;
                j.notify_email_operator = p.s("notify_email_operator_name", 11);
                j.notify_netsend_operator = p.s("notify_netsend_operator_name", 12);
                j.notify_page_operator = p.s("notify_page_operator_name", 13);
                j.delete_level = p.i("delete_level", 14).unwrap_or(0) as i32;
                o.outputs.push((p.out_name("job_id", 15), vg(id)));
            }
            "sp_update_job" => {
                let id = self.find_job(p)?;
                let new_name = p.s("new_name", usize::MAX);
                if let Some(n) = &new_name {
                    if self.get_job_by_name(n).map(|j| j.job_id != id).unwrap_or(false) {
                        return Err(sql_err(14261, format!("The specified @new_name ('{}') already exists.", n)));
                    }
                }
                let cat = p.s("category_name", usize::MAX);
                let j = self.store.jobs.get_mut(&id).unwrap();
                if let Some(n) = new_name {
                    j.name = n;
                }
                if let Some(v) = p.i("enabled", usize::MAX) {
                    j.enabled = v != 0;
                }
                if let Some(v) = p.s("description", usize::MAX) {
                    j.description = v;
                }
                if let Some(v) = p.i("start_step_id", usize::MAX) {
                    j.start_step_id = v as i32;
                }
                if let Some(v) = cat {
                    j.category = v;
                }
                if let Some(v) = p.s("owner_login_name", usize::MAX) {
                    j.owner = v;
                }
                if let Some(v) = p.i("notify_level_eventlog", usize::MAX) {
                    j.notify_level_eventlog = v as i32;
                }
                if let Some(v) = p.i("notify_level_email", usize::MAX) {
                    j.notify_level_email = v as i32;
                }
                if let Some(v) = p.i("notify_level_netsend", usize::MAX) {
                    j.notify_level_netsend = v as i32;
                }
                if let Some(v) = p.i("notify_level_page", usize::MAX) {
                    j.notify_level_page = v as i32;
                }
                if let Some(v) = p.s("notify_email_operator_name", usize::MAX) {
                    j.notify_email_operator = Some(v).filter(|x| !x.is_empty());
                }
                if let Some(v) = p.s("notify_netsend_operator_name", usize::MAX) {
                    j.notify_netsend_operator = Some(v).filter(|x| !x.is_empty());
                }
                if let Some(v) = p.s("notify_page_operator_name", usize::MAX) {
                    j.notify_page_operator = Some(v).filter(|x| !x.is_empty());
                }
                if let Some(v) = p.i("delete_level", usize::MAX) {
                    j.delete_level = v as i32;
                }
                j.version_number += 1;
                j.modified_at = det::now_utc();
            }
            "sp_delete_job" => {
                let id = self.find_job(p)?;
                let nos: Vec<i32> = self.store.jobs[&id].schedules.iter().map(|s| s.schedule_no).collect();
                self.store.jobs.remove(&id);
                if p.i("delete_history", usize::MAX).unwrap_or(1) != 0 {
                    self.store.history.retain(|h| h.job_id != id);
                }
                if p.i("delete_unused_schedule", usize::MAX).unwrap_or(1) != 0 {
                    for n in nos {
                        self.drop_if_unused(n);
                    }
                }
            }
            "sp_start_job" => {
                dirty = false;
                let id = self.find_job(p)?;
                o.messages.push(format!("Job '{}' started successfully.", self.store.jobs[&id].name));
                o.start_job = Some(id);
            }
            "sp_stop_job" => {
                dirty = false;
                if p.get("job_name", 0).is_some() || p.get("job_id", usize::MAX).is_some() {
                    self.find_job(p)?;
                }
            }
            "sp_add_jobstep" => {
                let id = self.find_job(p)?;
                let sname = p.s("step_name", usize::MAX).ok_or_else(|| sql_err(14043, "Parameter '@step_name' cannot be NULL."))?;
                let j = self.store.jobs.get_mut(&id).unwrap();
                if j.steps.iter().any(|s| s.step_name.eq_ignore_ascii_case(&sname)) {
                    return Err(sql_err(14261, format!("The specified @step_name ('{}') already exists.", sname)));
                }
                let max = j.steps.iter().map(|s| s.step_id).max().unwrap_or(0) as i64;
                let sid = p.i("step_id", usize::MAX).unwrap_or(max + 1);
                if sid < 1 || sid > max + 1 {
                    return Err(sql_err(14264, format!("The specified @step_id ({}) is invalid (valid values are: 1 through {}).", sid, max + 1)));
                }
                for s in j.steps.iter_mut().filter(|s| s.step_id as i64 >= sid) {
                    s.step_id += 1;
                }
                let mut s = JobStep::new(sid as u32, sname, p.s("database_name", usize::MAX).unwrap_or_else(|| "master".into()), p.s("command", usize::MAX).unwrap_or_default());
                s.subsystem = p.s("subsystem", usize::MAX).unwrap_or_else(|| "TSQL".into());
                s.additional_parameters = p.s("additional_parameters", usize::MAX);
                s.cmdexec_success_code = p.i("cmdexec_success_code", usize::MAX).unwrap_or(0) as i32;
                s.on_success = mk_act(p.i("on_success_action", usize::MAX).unwrap_or(1), p.i("on_success_step_id", usize::MAX).unwrap_or(0), StepAction::QuitWithSuccess);
                s.on_fail = mk_act(p.i("on_fail_action", usize::MAX).unwrap_or(2), p.i("on_fail_step_id", usize::MAX).unwrap_or(0), StepAction::QuitWithFailure);
                s.server = p.s("server", usize::MAX);
                s.database_user_name = p.s("database_user_name", usize::MAX);
                s.retry_attempts = p.i("retry_attempts", usize::MAX).unwrap_or(0).max(0) as u32;
                s.retry_interval_secs = p.i("retry_interval", usize::MAX).unwrap_or(0).max(0) as u64 * 60;
                s.os_run_priority = p.i("os_run_priority", usize::MAX).unwrap_or(0) as i32;
                s.output_file_name = p.s("output_file_name", usize::MAX);
                s.flags = p.i("flags", usize::MAX).unwrap_or(0) as i32;
                j.steps.push(s);
                j.steps.sort_by_key(|s| s.step_id);
                j.version_number += 1;
                j.modified_at = det::now_utc();
            }
            "sp_update_jobstep" => {
                let id = self.find_job(p)?;
                let sid = p.i("step_id", usize::MAX);
                let sname = p.s("step_name", usize::MAX);
                let new_name = p.s("new_name", usize::MAX);
                let j = self.store.jobs.get_mut(&id).unwrap();
                let s = j
                    .steps
                    .iter_mut()
                    .find(|s| match (sid, &sname) {
                        (Some(i), _) => s.step_id as i64 == i,
                        (None, Some(n)) => s.step_name.eq_ignore_ascii_case(n),
                        _ => false,
                    })
                    .ok_or_else(|| sql_err(14262, "The specified @step_id/@step_name does not exist."))?;
                if let Some(n) = new_name.or(if sid.is_some() { sname } else { None }) {
                    s.step_name = n;
                }
                if let Some(v) = p.s("subsystem", usize::MAX) {
                    s.subsystem = v;
                }
                if let Some(v) = p.s("command", usize::MAX) {
                    s.command = v;
                }
                if let Some(v) = p.s("database_name", usize::MAX) {
                    s.database = v;
                }
                if let Some(v) = p.s("additional_parameters", usize::MAX) {
                    s.additional_parameters = Some(v);
                }
                if let Some(v) = p.i("on_success_action", usize::MAX) {
                    s.on_success = mk_act(v, p.i("on_success_step_id", usize::MAX).unwrap_or(0), s.on_success);
                }
                if let Some(v) = p.i("on_fail_action", usize::MAX) {
                    s.on_fail = mk_act(v, p.i("on_fail_step_id", usize::MAX).unwrap_or(0), s.on_fail);
                }
                if let Some(v) = p.i("retry_attempts", usize::MAX) {
                    s.retry_attempts = v.max(0) as u32;
                }
                if let Some(v) = p.i("retry_interval", usize::MAX) {
                    s.retry_interval_secs = v.max(0) as u64 * 60;
                }
                if let Some(v) = p.s("output_file_name", usize::MAX) {
                    s.output_file_name = Some(v);
                }
                if let Some(v) = p.s("database_user_name", usize::MAX) {
                    s.database_user_name = Some(v);
                }
                if let Some(v) = p.s("server", usize::MAX) {
                    s.server = Some(v);
                }
                if let Some(v) = p.i("flags", usize::MAX) {
                    s.flags = v as i32;
                }
                j.version_number += 1;
                j.modified_at = det::now_utc();
            }
            "sp_delete_jobstep" => {
                let id = self.find_job(p)?;
                let sid = p.i("step_id", usize::MAX).ok_or_else(|| sql_err(14043, "Parameter '@step_id' cannot be NULL."))?;
                let j = self.store.jobs.get_mut(&id).unwrap();
                if sid == 0 {
                    j.steps.clear();
                } else {
                    if !j.steps.iter().any(|s| s.step_id as i64 == sid) {
                        return Err(sql_err(14262, format!("The specified @step_id ('{}') does not exist.", sid)));
                    }
                    j.steps.retain(|s| s.step_id as i64 != sid);
                    for s in j.steps.iter_mut().filter(|s| s.step_id as i64 > sid) {
                        s.step_id -= 1;
                    }
                }
                j.version_number += 1;
                j.modified_at = det::now_utc();
            }
            "sp_add_schedule" | "sp_add_jobschedule" => {
                let (job, nm, en, ft) = if name == "sp_add_schedule" {
                    (None, p.s("schedule_name", 0), p.i("enabled", 1), 2)
                } else {
                    (Some(self.find_job(p)?), p.s("name", 2), p.i("enabled", 3), 4)
                };
                let nm = nm.ok_or_else(|| sql_err(14043, "Parameter '@schedule_name' cannot be NULL."))?;
                if self.store.schedules.iter().any(|s| s.name.eq_ignore_ascii_case(&nm)) && job.is_none() {
                    return Err(sql_err(14261, format!("The specified @schedule_name ('{}') already exists.", nm)));
                }
                let spec = spec_from(p, ScheduleSpec::default(), ft);
                let s = self.register_schedule(JobSchedule::from_spec(nm, spec, en.unwrap_or(1) != 0));
                if let Some(j) = job {
                    self.attach(j, s.schedule_no)?;
                }
                o.outputs.push((p.out_name("schedule_id", usize::MAX), vi(s.schedule_no)));
                o.outputs.push((p.out_name("schedule_uid", usize::MAX), vg(s.schedule_id)));
            }
            "sp_update_schedule" | "sp_update_jobschedule" => {
                let no = if name == "sp_update_schedule" { self.find_schedule_no(p)? } else {
                    let id = self.find_job(p)?;
                    let n = p.s("name", usize::MAX);
                    let sid = p.i("schedule_id", usize::MAX);
                    self.store.jobs[&id].schedules.iter().find(|s| Some(s.schedule_no as i64) == sid || n.as_deref().map(|x| x.eq_ignore_ascii_case(&s.name)).unwrap_or(false)).map(|s| s.schedule_no)
                        .ok_or_else(|| sql_err(14262, "The specified schedule does not exist."))?
                };
                let ft = if name == "sp_update_schedule" { 4 } else { 5 };
                let new_name = p.s("new_name", usize::MAX);
                let en = p.i("enabled", usize::MAX);
                let m = self.store.schedules.iter_mut().find(|s| s.schedule_no == no).unwrap();
                m.spec = spec_from(p, m.spec.clone(), ft);
                if let Some(n) = new_name {
                    m.name = n;
                }
                if let Some(e) = en {
                    m.enabled = e != 0;
                }
                m.modified_at = det::now_utc();
                m.next_run_at = m.compute_next_run(det::now_utc());
                let fresh = m.clone();
                for j in self.store.jobs.values_mut() {
                    for s in j.schedules.iter_mut().filter(|s| s.schedule_no == no) {
                        let last = s.last_run_at;
                        *s = fresh.clone();
                        s.last_run_at = last;
                        if s.kind == ScheduleKind::SpecUtc && last.is_some_and(|last| s.next_run_at.is_some_and(|next| next <= last)) {
                            s.next_run_at = last.and_then(|last| s.compute_next_run(last));
                        }
                    }
                }
            }
            "sp_delete_schedule" | "sp_delete_jobschedule" => {
                let no = self.find_schedule_no(p)?;
                let used = self.store.jobs.values().filter(|j| j.schedules.iter().any(|s| s.schedule_no == no)).count();
                if used > 0 && p.i("force_delete", usize::MAX).unwrap_or(0) == 0 && name == "sp_delete_schedule" {
                    return Err(sql_err(14368, "Schedule cannot be deleted because it is attached to one or more jobs. Use @force_delete = 1 or detach it first."));
                }
                for j in self.store.jobs.values_mut() {
                    j.schedules.retain(|s| s.schedule_no != no);
                }
                self.store.schedules.retain(|s| s.schedule_no != no);
            }
            "sp_attach_schedule" => {
                let id = self.find_job(p)?;
                let no = self.find_schedule_no(p)?;
                self.attach(id, no)?;
            }
            "sp_detach_schedule" => {
                let id = self.find_job(p)?;
                let no = self.find_schedule_no(p)?;
                let j = self.store.jobs.get_mut(&id).unwrap();
                if !j.schedules.iter().any(|s| s.schedule_no == no) {
                    return Err(sql_err(14374, "The specified schedule is not attached to the specified job."));
                }
                j.schedules.retain(|s| s.schedule_no != no);
                if p.i("delete_unused_schedule", usize::MAX).unwrap_or(0) != 0 {
                    self.drop_if_unused(no);
                }
            }
            "sp_add_jobserver" | "sp_delete_jobserver" => {
                let id = self.find_job(p)?;
                self.store.jobs.get_mut(&id).unwrap().server_attached = name == "sp_add_jobserver";
            }
            "sp_purge_jobhistory" => {
                let id = if p.get("job_name", 0).is_some() || p.get("job_id", usize::MAX).is_some() { Some(self.find_job(p)?) } else { None };
                let before = self.store.history.len();
                self.store.history.retain(|h| id.map(|i| h.job_id != i).unwrap_or(false));
                if id.is_none() {
                    self.store.purged += before as i64;
                }
            }
            "sp_verify_job_identifiers" => {
                dirty = false;
                let id = match p.s("job_name", 2).and_then(|n| self.get_job_by_name(&n).map(|j| j.job_id)) {
                    Some(i) => i,
                    None => p.guid("job_id", 3).filter(|i| self.store.jobs.contains_key(i)).ok_or_else(|| sql_err(14262, "The specified job does not exist."))?,
                };
                o.outputs.push((p.out_name("job_name", 2), vs(&self.store.jobs[&id].name)));
                o.outputs.push((p.out_name("job_id", 3), vg(id)));
            }
            _ => return self.call_proc_b(name, p, login),
        }
        if dirty {
            self.persist()?;
        }
        Ok(o)
    }

    fn job_help_row(&self, j: &Job) -> Vec<SqlValue> {
        let l = self.last_run(j.job_id);
        let n = self.next_run(j);
        vec![
            vg(j.job_id), vs("(local)"), vs(&j.name), vt(j.enabled as i32), vs(&j.description), vi(j.start_step_id),
            vs(&j.category), vs(&j.owner), vi(j.notify_level_eventlog), vi(j.notify_level_email),
            vi(j.notify_level_netsend), vi(j.notify_level_page), vo(&j.notify_email_operator),
            vo(&j.notify_netsend_operator), vo(&j.notify_page_operator), vi(j.delete_level), vd(j.created_at),
            vd(j.modified_at), vi(j.version_number), vi(l.map(|h| ymd(h.started_at)).unwrap_or(0)),
            vi(l.map(|h| hms(h.started_at)).unwrap_or(0)), vi(l.map(|h| outcome(h.status)).unwrap_or(5)),
            vi(n.map(|(_, t)| ymd(t)).unwrap_or(0)), vi(n.map(|(_, t)| hms(t)).unwrap_or(0)),
            vi(n.map(|(i, _)| i).unwrap_or(0)), vi(4), vs(""), vi(0), vi(!j.steps.is_empty() as i32),
            vi(!j.schedules.is_empty() as i32), vi(j.server_attached as i32), vi(1),
        ]
    }

    fn sched_desc(s: &JobSchedule) -> String {
        let p = &s.spec;
        match p.freq_type {
            1 => "One time".into(),
            4 => format!("Occurs every {} day(s)", p.freq_interval.max(1)),
            8 => format!("Occurs every {} week(s)", p.freq_recurrence_factor.max(1)),
            16 => format!("Occurs every {} month(s) on day {}", p.freq_recurrence_factor.max(1), p.freq_interval),
            64 => "Start automatically when SQL Server Agent starts".into(),
            128 => "Start whenever the CPUs become idle".into(),
            _ => "Unknown schedule".into(),
        }
    }

    fn help_schedule_rows(&self, only_job: Option<Uuid>, sel: Option<i32>) -> Vec<Vec<SqlValue>> {
        self.store
            .schedules
            .iter()
            .filter(|s| sel.map(|n| n == s.schedule_no).unwrap_or(true))
            .filter(|s| only_job.map(|j| self.store.jobs[&j].schedules.iter().any(|x| x.schedule_no == s.schedule_no)).unwrap_or(true))
            .map(|s| {
                let b = Self::sched_row(s);
                let jc = self.store.jobs.values().filter(|j| j.schedules.iter().any(|x| x.schedule_no == s.schedule_no)).count();
                let mut r = vec![b[0].clone(), b[1].clone(), vs(&s.name)];
                r.extend(b[2..].iter().cloned());
                r.extend([vd(s.created_at), vs(&Self::sched_desc(s)), vi(jc as i32)]);
                r
            })
            .collect()
    }

    fn call_proc_b(&mut self, name: &str, p: &P, login: &str) -> CasResult<ProcOut> {
        let mut o = ProcOut::default();
        let mut dirty = true;
        match name {
            "sp_help_job" => {
                dirty = false;
                let jobs: Vec<Job> = if p.get("job_name", 1).is_some() || p.get("job_id", 0).is_some() {
                    let id = match p.guid("job_id", 0) {
                        Some(i) => i,
                        None => self.find_job(&P(&[(Some("@job_name".into()), p.get("job_name", 1).cloned().unwrap_or(SqlValue::Null), false)]))?,
                    };
                    self.store.jobs.get(&id).cloned().into_iter().collect()
                } else {
                    let en = p.i("enabled", 5);
                    self.list_jobs().into_iter().filter(|j| en.map(|e| (e != 0) == j.enabled).unwrap_or(true)).collect()
                };
                let cols = "job_id:g,originating_server:s,name:s,enabled:t,description:q,start_step_id:i,category:s,owner:s,notify_level_eventlog:i,notify_level_email:i,notify_level_netsend:i,notify_level_page:i,notify_email_operator:s,notify_netsend_operator:s,notify_page_operator:s,delete_level:i,date_created:d,date_modified:d,version_number:i,last_run_date:i,last_run_time:i,last_run_outcome:i,next_run_date:i,next_run_time:i,next_run_schedule_id:i,current_execution_status:i,current_execution_step:s,current_retry_attempt:i,has_step:i,has_schedule:i,has_target:i,type:i";
                o.tables.push(tbl(cols, jobs.iter().map(|j| self.job_help_row(j)).collect()));
                if p.get("job_name", 1).is_some() || p.get("job_id", 0).is_some() {
                    if let Some(j) = jobs.first() {
                        o.tables.push(self.help_steps(j));
                        o.tables.push(tbl("schedule_id:i,schedule_name:s,enabled:i,freq_type:i,freq_interval:i,freq_subday_type:i,freq_subday_interval:i,freq_relative_interval:i,freq_recurrence_factor:i,active_start_date:i,active_end_date:i,active_start_time:i,active_end_time:i,date_created:d,schedule_description:m,next_run_date:i,next_run_time:i,schedule_uid:g,job_count:i", self.job_sched_rows(j)));
                        o.tables.push(tbl("server_id:i,server_name:s,enlist_date:d,last_poll_date:d", if j.server_attached { vec![vec![vi(0), vs("(local)"), vd(j.created_at), vd(j.created_at)]] } else { vec![] }));
                    }
                }
            }
            "sp_help_jobstep" => {
                dirty = false;
                let id = self.find_job(p)?;
                let mut t = self.help_steps(&self.store.jobs[&id]);
                if let Some(sid) = p.i("step_id", usize::MAX) {
                    t.rows.retain(|r| r[0] == vi(sid as i32));
                }
                o.tables.push(t);
            }
            "sp_help_jobschedule" => {
                dirty = false;
                let id = self.find_job(p)?;
                let sid = p.i("schedule_id", usize::MAX);
                let mut rows = self.job_sched_rows(&self.store.jobs[&id]);
                if let Some(s) = sid {
                    rows.retain(|r| r[0] == vi(s as i32));
                }
                o.tables.push(tbl("schedule_id:i,schedule_name:s,enabled:i,freq_type:i,freq_interval:i,freq_subday_type:i,freq_subday_interval:i,freq_relative_interval:i,freq_recurrence_factor:i,active_start_date:i,active_end_date:i,active_start_time:i,active_end_time:i,date_created:d,schedule_description:m,next_run_date:i,next_run_time:i,schedule_uid:g,job_count:i", rows));
            }
            "sp_help_schedule" => {
                dirty = false;
                let sel = if p.get("schedule_id", 0).is_some() || p.get("schedule_name", 1).is_some() {
                    Some(self.find_schedule_no(&P(&[
                        (Some("schedule_id".into()), p.get("schedule_id", 0).cloned().unwrap_or(SqlValue::Null), false),
                        (Some("schedule_name".into()), p.get("schedule_name", 1).cloned().unwrap_or(SqlValue::Null), false),
                    ]))?)
                } else {
                    None
                };
                o.tables.push(tbl("schedule_id:i,schedule_uid:g,schedule_name:s,enabled:i,freq_type:i,freq_interval:i,freq_subday_type:i,freq_subday_interval:i,freq_relative_interval:i,freq_recurrence_factor:i,active_start_date:i,active_end_date:i,active_start_time:i,active_end_time:i,date_created:d,schedule_description:m,job_count:i", self.help_schedule_rows(None, sel)));
            }
            "sp_help_jobserver" => {
                dirty = false;
                let id = self.find_job(p)?;
                let j = &self.store.jobs[&id];
                o.tables.push(tbl("server_id:i,server_name:s,enlist_date:d,last_poll_date:d", if j.server_attached { vec![vec![vi(0), vs("(local)"), vd(j.created_at), vd(j.created_at)]] } else { vec![] }));
            }
            "sp_help_jobhistory" => {
                dirty = false;
                let id = if p.get("job_id", 0).is_some() || p.get("job_name", 2).is_some() {
                    Some(self.find_job(&P(&[
                        (Some("job_id".into()), p.get("job_id", 0).cloned().unwrap_or(SqlValue::Null), false),
                        (Some("job_name".into()), p.get("job_name", 2).cloned().unwrap_or(SqlValue::Null), false),
                    ]))?)
                } else {
                    None
                };
                let full = p.s("mode", 15).map(|m| m.eq_ignore_ascii_case("FULL")).unwrap_or(false);
                let step = p.i("step_id", 1);
                let status = p.i("run_status", 8);
                let mut hs: Vec<(usize, &JobHistoryEntry)> = self.store.history.iter().enumerate()
                    .filter(|(_, h)| !det::is_active() || self.store.raft_owners.contains_key(&h.job_id))
                    .filter(|(_, h)| id.map(|i| i == h.job_id).unwrap_or(true))
                    .filter(|(_, h)| step.map(|s| s == h.step_id as i64).unwrap_or(true))
                    .filter(|(_, h)| status.map(|s| s == outcome(h.status) as i64).unwrap_or(true)).collect();
                hs.reverse();
                let jn = |h: &JobHistoryEntry| self.store.jobs.get(&h.job_id).map(|j| j.name.clone()).unwrap_or_default();
                if full {
                    let rows = hs.iter().map(|(i, h)| vec![vi(self.store.purged as i32 + *i as i32 + 1), vg(h.job_id), vs(&jn(h)), vi(h.step_id as i32), vs(&self.step_name(h.job_id, h.step_id)), vi(0), vi(0), vs(&h.message), vi(outcome(h.status)), vi(ymd(h.started_at)), vi(hms(h.started_at)), vi(dur_hms(h.duration_ms)), vs(""), vs(""), vs(""), vi(0), vs("(local)")]).collect();
                    o.tables.push(tbl("instance_id:i,job_id:g,job_name:s,step_id:i,step_name:s,sql_message_id:i,sql_severity:i,message:m,run_status:i,run_date:i,run_time:i,run_duration:i,operator_emailed:s,operator_netsent:s,operator_paged:s,retries_attempted:i,server:s", rows));
                } else {
                    let rows = hs.iter().filter(|(_, h)| h.step_id == 0).map(|(_, h)| vec![vg(h.job_id), vs(&jn(h)), vi(outcome(h.status)), vi(ymd(h.started_at)), vi(hms(h.started_at)), vi(dur_hms(h.duration_ms)), vs(""), vs(""), vs(""), vi(0), vs("(local)")]).collect();
                    o.tables.push(tbl("job_id:g,job_name:s,run_status:i,run_date:i,run_time:i,run_duration:i,operator_emailed:s,operator_netsent:s,operator_paged:s,retries_attempted:i,server:s", rows));
                }
            }
            "sp_help_jobactivity" => {
                dirty = false;
                let mut t = self.t_activity();
                t.cols.insert(0, ("job_name".into(), ty('s')));
                for (r, j) in t.rows.iter_mut().zip(self.list_jobs()) {
                    r.insert(0, vs(&j.name));
                }
                o.tables.push(t);
            }
            "sp_add_operator" => {
                let n = p.s("name", 0).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                if self.store.operators.values().any(|x| x.name.eq_ignore_ascii_case(&n)) {
                    return Err(sql_err(14261, format!("The specified @name ('{}') already exists.", n)));
                }
                let mut op = self.create_operator_in_memory(n, p.s("email_address", 2))?;
                let id = op.operator_id;
                let times = [("weekday_pager_start_time", 4), ("weekday_pager_end_time", 5), ("saturday_pager_start_time", 6), ("saturday_pager_end_time", 7), ("sunday_pager_start_time", 8), ("sunday_pager_end_time", 9)];
                let set = times.iter().any(|(n, i)| p.get(n, *i).is_some());
                let defaults = [80000, 180000, 80000, 180000, 80000, 180000];
                op.pager_times = if set { times.iter().enumerate().map(|(k, (n, i))| p.i(n, *i).unwrap_or(defaults[k] as i64) as i32).collect() } else { vec![] };
                op.enabled = p.i("enabled", 1).unwrap_or(1) != 0;
                op.pager_address = p.s("pager_address", 3);
                op.pager_days = p.i("pager_days", 10).unwrap_or(0) as i32;
                op.netsend_address = p.s("netsend_address", 11);
                op.category_name = p.s("category_name", 12);
                self.store.operators.insert(id, op);
            }
            "sp_update_operator" => {
                let n = p.s("name", 0).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                let new = p.s("new_name", 2);
                let id = self.store.operators.values().find(|x| x.name.eq_ignore_ascii_case(&n)).map(|x| x.operator_id).ok_or_else(|| sql_err(14262, format!("The specified @name ('{}') does not exist.", n)))?;
                let (t, d) = (
                    [("weekday_pager_start_time", 6), ("weekday_pager_end_time", 7), ("saturday_pager_start_time", 8), ("saturday_pager_end_time", 9), ("sunday_pager_start_time", 10), ("sunday_pager_end_time", 11)],
                    [80000, 180000, 80000, 180000, 80000, 180000],
                );
                let op = self.store.operators.get_mut(&id).unwrap();
                if let Some(v) = new {
                    for nt in self.store.notifications.iter_mut().filter(|x| x.1.eq_ignore_ascii_case(&op.name)) {
                        nt.1 = v.clone();
                    }
                    op.name = v;
                }
                if let Some(v) = p.i("enabled", 3) {
                    op.enabled = v != 0;
                }
                if let Some(v) = p.s("email_address", 4) {
                    op.email_address = Some(v);
                }
                if let Some(v) = p.s("pager_address", 5) {
                    op.pager_address = Some(v);
                }
                if t.iter().any(|(n, i)| p.get(n, *i).is_some()) {
                    op.pager_times = t.iter().enumerate().map(|(k, (n, i))| p.i(n, *i).unwrap_or(d[k] as i64) as i32).collect();
                }
                if let Some(v) = p.i("pager_days", 12) {
                    op.pager_days = v as i32;
                }
                if let Some(v) = p.s("netsend_address", 13) {
                    op.netsend_address = Some(v);
                }
                if let Some(v) = p.s("category_name", 14) {
                    op.category_name = Some(v);
                }
            }
            "sp_delete_operator" => {
                let n = p.s("name", 0).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                let id = self.store.operators.values().find(|x| x.name.eq_ignore_ascii_case(&n)).map(|x| x.operator_id).ok_or_else(|| sql_err(14262, format!("The specified @name ('{}') does not exist.", n)))?;
                self.store.operators.remove(&id);
                self.store.notifications.retain(|x| !x.1.eq_ignore_ascii_case(&n));
            }
            "sp_help_operator" => {
                dirty = false;
                let sel = p.s("operator_name", 0);
                let rows = self.list_operators().iter().filter(|x| sel.as_deref().map(|s| s.eq_ignore_ascii_case(&x.name)).unwrap_or(true)).map(|x| {
                    let mut r = self.op_row(x);
                    r.push(vs(x.category_name.as_deref().unwrap_or("[Uncategorized]")));
                    r
                }).collect();
                let mut t = self.t_operators();
                t.rows = rows;
                t.cols.last_mut().unwrap().0 = "category_name".into();
                t.cols.last_mut().unwrap().1 = ty('s');
                o.tables.push(t);
            }
            "sp_add_alert" | "sp_update_alert" => {
                let add = name == "sp_add_alert";
                let n = p.s("name", 0).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                let jid = match (p.guid("job_id", 9), p.s("job_name", 10)) {
                    (Some(i), _) if i != Uuid::nil() => Some(i),
                    (_, Some(jn)) => Some(self.get_job_by_name(&jn).ok_or_else(|| sql_err(14262, format!("The specified @job_name ('{}') does not exist.", jn)))?.job_id),
                    _ => None,
                };
                let (mp, sp) = (p.i("message_id", 1), p.i("severity", 2));
                if add {
                    if self.store.alerts.values().any(|x| x.name.eq_ignore_ascii_case(&n)) {
                        return Err(sql_err(14261, format!("The specified @name ('{}') already exists.", n)));
                    }
                    if (mp.unwrap_or(0) != 0) == (sp.unwrap_or(0) != 0) && p.s("performance_condition", 12).is_none() && p.named("wmi_query").is_none() {
                        return Err(sql_err(14500, "Supply either a message_id or a severity (but not both) for the alert."));
                    }
                    let no = self.store.alerts.values().map(|a| a.no).max().unwrap_or(0) + 1;
                    let a = Alert { no, alert_id: det::uuid_v4(), name: n.clone(), enabled: true, ..Default::default() };
                    self.store.alerts.insert(a.alert_id, a);
                }
                let id = self.store.alerts.values().find(|x| x.name.eq_ignore_ascii_case(&n)).map(|x| x.alert_id).ok_or_else(|| sql_err(14262, format!("The specified @name ('{}') does not exist.", n)))?;
                let (off, newn) = if add { (0, None) } else { (2, p.s("new_name", 1)) };
                let a = self.store.alerts.get_mut(&id).unwrap();
                let pos = |k: usize| k + off;
                if let Some(v) = newn {
                    a.name = v;
                }
                if add || p.get("message_id", pos(1)).is_some() {
                    a.message_id = p.i("message_id", pos(1)).filter(|v| *v != 0).map(|v| v as i32);
                }
                if add || p.get("severity", pos(2)).is_some() {
                    a.severity = p.i("severity", pos(2)).filter(|v| *v != 0).map(|v| v as u8);
                }
                if let Some(v) = p.i("enabled", pos(3)) {
                    a.enabled = v != 0;
                }
                if let Some(v) = p.i("delay_between_responses", pos(4)) {
                    a.delay_between_responses = v as i32;
                }
                if let Some(v) = p.s("notification_message", pos(5)) {
                    a.notification_message = Some(v);
                }
                if let Some(v) = p.i("include_event_description_in", pos(6)) {
                    a.include_event_description = v as i32;
                }
                if let Some(v) = p.s("database_name", pos(7)) {
                    a.database_name = Some(v);
                }
                if let Some(v) = p.s("event_description_keyword", pos(8)) {
                    a.event_description_keyword = Some(v);
                }
                if jid.is_some() {
                    a.job_id = jid;
                }
                if let Some(v) = p.s("performance_condition", pos(12)) {
                    a.performance_condition = Some(v);
                }
                if let Some(v) = p.s("category_name", pos(13)) {
                    a.category_name = Some(v);
                }
            }
            "sp_delete_alert" => {
                let n = p.s("name", 0).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                let id = self.store.alerts.values().find(|x| x.name.eq_ignore_ascii_case(&n)).map(|x| x.alert_id).ok_or_else(|| sql_err(14262, format!("The specified @name ('{}') does not exist.", n)))?;
                self.store.alerts.remove(&id);
                self.store.notifications.retain(|x| !x.0.eq_ignore_ascii_case(&n));
            }
            "sp_help_alert" => {
                dirty = false;
                let sel = p.s("alert_name", 0);
                let rows = self.list_alerts().iter().filter(|x| sel.as_deref().map(|s| s.eq_ignore_ascii_case(&x.name)).unwrap_or(true)).map(|a| {
                    let mut r = self.alert_row(a);
                    let jn = a.job_id.and_then(|i| self.store.jobs.get(&i)).map(|j| vs(&j.name)).unwrap_or(vs(""));
                    r.extend([jn, vi(self.has_notification(a)), vi(0), vo(&a.performance_condition), vs(a.category_name.as_deref().unwrap_or("[Uncategorized]")), SqlValue::Null, SqlValue::Null, vi(if a.performance_condition.is_some() { 2 } else { 1 })]);
                    r
                }).collect();
                let mut t = self.t_alerts();
                t.cols.truncate(21);
                t.cols.extend([("job_name", 's'), ("has_notification", 'i'), ("flags", 'i'), ("performance_condition", 'q'), ("category_name", 's'), ("wmi_namespace", 'n'), ("wmi_query", 'n'), ("type", 'i')].map(|(n, c)| (n.to_string(), ty(c))));
                t.rows = rows;
                o.tables.push(t);
            }
            "sp_add_notification" | "sp_update_notification" | "sp_delete_notification" => {
                let a = p.s("alert_name", 0).ok_or_else(|| sql_err(14043, "Parameter '@alert_name' cannot be NULL."))?;
                let op = p.s("operator_name", 1).ok_or_else(|| sql_err(14043, "Parameter '@operator_name' cannot be NULL."))?;
                if !self.store.alerts.values().any(|x| x.name.eq_ignore_ascii_case(&a)) {
                    return Err(sql_err(14262, format!("The specified @alert_name ('{}') does not exist.", a)));
                }
                if !self.store.operators.values().any(|x| x.name.eq_ignore_ascii_case(&op)) {
                    return Err(sql_err(14262, format!("The specified @operator_name ('{}') does not exist.", op)));
                }
                let m = p.i("notification_method", 2).unwrap_or(1) as i32;
                self.store.notifications.retain(|x| !(x.0.eq_ignore_ascii_case(&a) && x.1.eq_ignore_ascii_case(&op)));
                if name != "sp_delete_notification" {
                    self.store.notifications.push((a, op, m));
                }
            }
            "sp_help_notification" => {
                dirty = false;
                o.tables.push(self.t_notifications());
            }
            "sp_add_category" | "sp_delete_category" | "sp_update_category" => {
                let class = match p.s("class", 0).unwrap_or_else(|| "JOB".into()).to_ascii_uppercase().as_str() {
                    "ALERT" => 2,
                    "OPERATOR" => 3,
                    _ => 1,
                };
                let n = p.s("name", if name == "sp_add_category" { 2 } else { 1 }).ok_or_else(|| sql_err(14043, "Parameter '@name' cannot be NULL."))?;
                let exists = self.all_categories().into_iter().any(|(_, c, _, x)| c == class && x.eq_ignore_ascii_case(&n));
                match name {
                    "sp_add_category" => {
                        if exists {
                            return Err(sql_err(14261, format!("The specified @name ('{}') already exists.", n)));
                        }
                        let id = self.store.categories.iter().map(|c| c.id).max().unwrap_or(99).max(99) + 1;
                        let ctype = if p.s("type", 1).map(|t| t.eq_ignore_ascii_case("NONE")).unwrap_or(false) { 3 } else { 1 };
                        self.store.categories.push(CategoryRec { id, class, ctype, name: n });
                    }
                    "sp_delete_category" => {
                        if !self.store.categories.iter().any(|c| c.class == class && c.name.eq_ignore_ascii_case(&n)) {
                            return Err(sql_err(14262, format!("The specified @name ('{}') does not exist.", n)));
                        }
                        self.store.categories.retain(|c| !(c.class == class && c.name.eq_ignore_ascii_case(&n)));
                    }
                    _ => {
                        if let (Some(c), Some(nn)) = (self.store.categories.iter_mut().find(|c| c.class == class && c.name.eq_ignore_ascii_case(&n)), p.s("new_name", 2)) {
                            c.name = nn;
                        }
                    }
                }
            }
            "sp_help_category" => {
                dirty = false;
                let class = match p.s("class", 0).unwrap_or_else(|| "JOB".into()).to_ascii_uppercase().as_str() {
                    "ALERT" => 2,
                    "OPERATOR" => 3,
                    _ => 1,
                };
                let sel = p.s("name", 2);
                let rows = self.all_categories().into_iter().filter(|(_, c, _, n)| *c == class && sel.as_deref().map(|s| s.eq_ignore_ascii_case(n)).unwrap_or(true)).map(|(i, _, t, n)| vec![vi(i), vt(t), vs(&n)]).collect();
                o.tables.push(tbl("category_id:i,category_type:t,name:s", rows));
            }
            // Sem administracao multi-servidor (MSX/TSX): nenhum servidor-alvo inscrito.
            "sp_help_targetserver" => {
                dirty = false;
                o.tables.push(tbl("server_id:i,server_name:s,location:q,time_zone_adjustment:i,enlist_date:d,last_poll_date:d,status:i,unread_instructions:i,local_time:d,enlisted_by_nt_user:q,poll_interval:i", vec![]));
            }
            "sp_help_proxy" => {
                dirty = false;
                o.tables.push(tbl("proxy_id:i,name:s,credential_identity:s,enabled:t,description:q,user_sid:v,credential_id:i,credential_identity_exists:i", vec![]));
            }
            "sp_get_sqlagent_properties" => {
                dirty = false;
                o.tables.push(tbl("auto_start:i,msx_server_name:s,sqlagent_type:i,startup_account:q,sqlserver_restart:i,jobhistory_max_rows:i,jobhistory_max_rows_per_job:i,errorlog_file:q,errorlogging_level:i,error_recipient:q,monitor_autostart:i,local_host_server:s,job_shutdown_timeout:i,cmdexec_account:v,regular_connections:i,host_login_name:s,host_login_password:v,login_timeout:i,idle_cpu_percent:i,idle_cpu_duration:i,oem_errorlog:i,sysadmin_only:i,email_profile:s,email_save_in_sent_folder:i,cpu_poller_enabled:i,replace_alert_tokens_enabled:i", vec![vec![
                    vi(1), SqlValue::Null, vi(1), vs("casSQL"), vi(1), vi(1000), vi(100), cassql_core::error_log::AGENT.path().map_or_else(|| vs("SQLAGENT.OUT"), |path| SqlValue::String(path.display().to_string())), vi(3), vs(""), vi(1), vs(""), vi(15), SqlValue::Null, vi(0), vs(""), SqlValue::Null, vi(30), vi(10), vi(600), vi(0), vi(1), vs(""), vi(0), vi(0), vi(0),
                ]]));
            }
            "xp_sqlagent_enum_jobs" => {
                dirty = false;
                let rows = self.list_jobs().iter().map(|j| {
                    let l = self.last_run(j.job_id);
                    let n = self.next_run(j);
                    vec![vg(j.job_id), vi(l.map(|h| ymd(h.started_at)).unwrap_or(0)), vi(l.map(|h| hms(h.started_at)).unwrap_or(0)), vi(n.map(|(_, t)| ymd(t)).unwrap_or(0)), vi(n.map(|(_, t)| hms(t)).unwrap_or(0)), vi(n.map(|(i, _)| i).unwrap_or(0)), vi(0), vi(0), vi(0), vi(0), vi(0), vi(0), vi(4)]
                }).collect();
                o.tables.push(tbl("job_id:g,last_run_date:i,last_run_time:i,next_run_date:i,next_run_time:i,next_run_schedule_id:i,requested_to_run:i,request_source:i,request_source_id:s,running:i,current_step:i,current_retry_attempt:i,job_state:i", rows));
            }
            "xp_sqlagent_is_starting" | "xp_sqlagent_notify" | "xp_sqlagent_monitor" | "xp_sqlagent_param" => {
                dirty = false;
            }
            "xp_servicecontrol" => {
                dirty = false;
                o.tables.push(tbl("Current Service State:s", vec![vec![vs("Running.")]]));
            }
            other => return Err(sql_err(2812, format!("Could not find stored procedure '{}'.", other))),
        }
        let _ = login;
        if dirty {
            self.persist()?;
        }
        Ok(o)
    }

    fn help_steps(&self, j: &Job) -> AgentTable {
        let rows = j
            .steps
            .iter()
            .map(|s| {
                let r = self.step_row(j, s);
                let mut v = vec![r[1].clone(), r[2].clone(), r[3].clone(), r[4].clone()];
                v.extend(r[5..].iter().take(20).cloned());
                v
            })
            .collect();
        tbl("step_id:i,step_name:s,subsystem:s,command:n,flags:i,cmdexec_success_code:i,on_success_action:t,on_success_step_id:i,on_fail_action:t,on_fail_step_id:i,server:s,database_name:s,database_user_name:s,retry_attempts:i,retry_interval:i,os_run_priority:i,output_file_name:q,last_run_outcome:i,last_run_duration:i,last_run_retries:i,last_run_date:i,last_run_time:i,proxy_id:i", rows_fix(rows))
    }

    fn job_sched_rows(&self, j: &Job) -> Vec<Vec<SqlValue>> {
        j.schedules
            .iter()
            .map(|s| {
                let b = Self::sched_row(s);
                let n = s.next_run_at.filter(|_| s.enabled);
                let mut r = vec![b[0].clone(), vs(&s.name)];
                r.extend(b[2..].iter().cloned());
                r.extend([vd(s.created_at), vs(&Self::sched_desc(s)), vi(n.map(ymd).unwrap_or(0)), vi(n.map(hms).unwrap_or(0)), b[1].clone(), vi(1)]);
                r
            })
            .collect()
    }
}

/// `step_row` has 25 values; the help layout drops `additional_parameters` (index 6 of the row) — keep 23 columns.
fn rows_fix(rows: Vec<Vec<SqlValue>>) -> Vec<Vec<SqlValue>> {
    rows.into_iter()
        .map(|mut r| {
            // r = [step_id, name, subsystem, command, flags, additional_parameters, cmdexec, on_ok, ok_step, on_fail, fail_step, server, db, db_user, retries, interval, prio, outfile, l_outcome, l_dur, l_retries, l_date, l_time, proxy]
            r.remove(5);
            r
        })
        .collect()
}

fn spec_from(p: &P, mut s: ScheduleSpec, ft: usize) -> ScheduleSpec {
    let set = |name: &str, pos: usize, f: &mut i32| {
        if let Some(v) = p.i(name, pos) {
            *f = v as i32;
        }
    };
    set("freq_type", ft, &mut s.freq_type);
    set("freq_interval", ft + 1, &mut s.freq_interval);
    set("freq_subday_type", ft + 2, &mut s.freq_subday_type);
    set("freq_subday_interval", ft + 3, &mut s.freq_subday_interval);
    set("freq_relative_interval", ft + 4, &mut s.freq_relative_interval);
    set("freq_recurrence_factor", ft + 5, &mut s.freq_recurrence_factor);
    set("active_start_date", ft + 6, &mut s.active_start_date);
    set("active_end_date", ft + 7, &mut s.active_end_date);
    set("active_start_time", ft + 8, &mut s.active_start_time);
    set("active_end_time", ft + 9, &mut s.active_end_time);
    if s.freq_type == 0 {
        s.freq_type = 1;
    }
    if s.active_start_date == 0 {
        s.active_start_date = today_ymd();
    }
    s
}

/// Runs every step of `job` (T-SQL via `executor(database, command)`), honouring retries and
/// on_success/on_fail actions. Detached from `AgentManager` so the caller does not hold the agent lock.
/// Com `stopped` (a sessão que chamou foi encerrada), não espera outra tentativa nem começa outro passo.
pub fn execute_job<F>(job: &Job, invoker: &str, mut executor: F, stopped: impl Fn() -> bool) -> Vec<JobHistoryEntry>
where
    F: FnMut(&str, &str) -> Result<String, String>,
{
    let (run_id, t0, timer) = (det::uuid_v4(), det::now_utc(), Instant::now());
    let mut out = Vec::new();
    let mut idx = 0usize;
    let mut last = (0u32, String::new());
    let status = if job.steps.is_empty() {
        JobRunStatus::Failed
    } else {
        let mut hops = 0;
        'job: loop {
            hops += 1;
            let step = &job.steps[idx];
            last = (step.step_id, step.step_name.clone());
            let attempts = step.retry_attempts + 1;
            let mut ok = false;
            for a in 1..=attempts {
                let (started, tm) = (det::now_utc(), Instant::now());
                let res = match unsupported_subsystem(step) {
                    Some(e) => Err(e),
                    None => executor(&step.database, &step.command),
                };
                let retry = res.is_err() && a < attempts;
                ok = res.is_ok();
                out.push(JobHistoryEntry {
                    run_id,
                    job_id: job.job_id,
                    step_id: step.step_id,
                    status: if ok { JobRunStatus::Succeeded } else if retry { JobRunStatus::Retry } else { JobRunStatus::Failed },
                    message: res.unwrap_or_else(|e| e),
                    started_at: started,
                    duration_ms: tm.elapsed().as_millis() as u64,
                });
                if ok {
                    break;
                }
                let (pause, wait) = (Instant::now(), Duration::from_secs(if retry { step.retry_interval_secs } else { 0 }));
                while pause.elapsed() < wait && !stopped() {
                    std::thread::sleep(wait.saturating_sub(pause.elapsed()).min(Duration::from_millis(50)));
                }
                if retry && stopped() {
                    break 'job JobRunStatus::Canceled;
                }
            }
            match resolve_next_step(&job.steps, idx, if ok { step.on_success } else { step.on_fail }) {
                StepTransition::Next(n) if hops < MAX_STEP_TRANSITIONS && !stopped() => idx = n,
                StepTransition::Next(_) => break JobRunStatus::Canceled,
                StepTransition::Finish(s) => break s,
            }
        }
    };
    let msg = if job.steps.is_empty() {
        format!("The job failed.  The Job was invoked by {}.  The job has no steps.", invoker)
    } else {
        format!(
            "The job {}.  The Job was invoked by {}.  The last step to run was step {} ({}).",
            if status == JobRunStatus::Succeeded { "succeeded" } else { "failed" },
            invoker, last.0, last.1
        )
    };
    out.push(JobHistoryEntry { run_id, job_id: job.job_id, step_id: 0, status, message: msg, started_at: t0, duration_ms: timer.elapsed().as_millis() as u64 });
    out
}

/// ponytail: only TSQL steps run; other subsystems (CmdExec, PowerShell, SSIS...) fail with a clear message.
pub fn unsupported_subsystem(step: &JobStep) -> Option<String> {
    let s = step.subsystem.trim();
    (!s.eq_ignore_ascii_case("TSQL") && !s.eq_ignore_ascii_case("TransactSql")).then(|| {
        format!("The subsystem '{}' is not supported by casSQL Agent (only TSQL steps run).", s)
    })
}

impl AgentManager {
    pub fn invoker(&self) -> String {
        self.invoker.clone()
    }

    /// Stores the history of a run done by `execute_job` and advances `last_run_at` of the attached schedules' job.
    pub fn record_run(&mut self, job_id: Uuid, entries: Vec<JobHistoryEntry>) -> CasResult<()> {
        self.store.history.extend(entries);
        if let Some(j) = self.store.jobs.get_mut(&job_id) {
            j.modified_at = det::now_utc();
        }
        self.persist_run()
    }

    /// Arms `freq_type 64` ("start when SQL Server Agent starts") schedules so the first scheduler tick runs them.
    pub fn arm_startup_schedules(&mut self) {
        let now = det::now_utc();
        for j in self.store.jobs.values_mut() {
            for s in j.schedules.iter_mut().filter(|s| s.enabled && s.kind == ScheduleKind::Spec) {
                if s.spec.freq_type == 64 {
                    s.next_run_at = Some(now);
                } else if s.next_run_at.map(|t| t < now).unwrap_or(false) {
                    // missed while the server was down: SQL Server does not run it late, it waits for the next slot.
                    s.next_run_at = s.compute_next_run(now);
                }
            }
        }
    }
}
