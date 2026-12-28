use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

/// Live engine session telemetry (`sys.dm_exec_sessions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: i32,
    pub login_name: String,
    pub host_name: String,
    pub program_name: String,
    pub database_name: String,
    pub status: String,
    pub login_time: DateTime<Utc>,
    pub last_request_start: DateTime<Utc>,
    pub reads: u64,
    pub writes: u64,
    pub cpu_time_ms: u64,
    pub client_addr: String,
}

/// Currently executing request telemetry (`sys.dm_exec_requests`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestInfo {
    pub session_id: i32,
    pub request_id: u64,
    pub command: String,
    pub sql_text: String,
    pub status: String,
    pub start_time: DateTime<Utc>,
    pub wait_type: Option<String>,
    pub blocking_session_id: Option<i32>,
    pub database_name: String,
}

/// Active network connection telemetry (`sys.dm_exec_connections`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub session_id: i32,
    pub client_net_address: String,
    #[serde(default)]
    pub client_tcp_port: Option<u16>,
    #[serde(default)]
    pub local_net_address: Option<String>,
    pub local_tcp_port: u16,
    pub protocol_version: String,
    pub encrypt_option: bool,
    pub connect_time: DateTime<Utc>,
    pub num_reads: u64,
    pub num_writes: u64,
    /// `SQL`, `NTLM` ou `KERBEROS`.
    #[serde(default = "default_auth_scheme")]
    pub auth_scheme: String,
}

fn default_auth_scheme() -> String {
    "SQL".into()
}

impl ConnectionInfo {
    /// Default SQL Server TSQL Default TCP endpoint_id (`4`, matching `sys.endpoints`).
    pub fn endpoint_id(&self) -> i32 {
        4
    }

    /// Deterministic 16-byte GUID for `connection_id` derived from `(session_id, connect_time)`.
    pub fn connection_id_bytes(&self) -> [u8; 16] {
        let mut seed_hi = Vec::with_capacity(20);
        seed_hi.extend_from_slice(&self.session_id.to_le_bytes());
        seed_hi.extend_from_slice(&self.connect_time.timestamp_nanos_opt().unwrap_or(0).to_le_bytes());
        seed_hi.extend_from_slice(b"conn-hi");
        let hi = fnv1a_64(&seed_hi);

        let mut seed_lo = Vec::with_capacity(20);
        seed_lo.extend_from_slice(&self.session_id.to_le_bytes());
        seed_lo.extend_from_slice(&self.local_tcp_port.to_le_bytes());
        seed_lo.extend_from_slice(b"conn-lo");
        let lo = fnv1a_64(&seed_lo);

        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&hi.to_le_bytes());
        bytes[8..].copy_from_slice(&lo.to_le_bytes());
        bytes[6] = (bytes[6] & 0x0F) | 0x40; // RFC 4122 version 4
        bytes[8] = (bytes[8] & 0x3F) | 0x80; // RFC 4122 variant
        bytes
    }

    /// Formats `connection_id` as a canonical hyphenated UUID string.
    pub fn connection_id_string(&self) -> String {
        format_guid(&self.connection_id_bytes())
    }
}

/// Aggregated query execution statistics (`sys.dm_exec_query_stats` / Query Store foundation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryStat {
    pub sql_hash: u64,
    pub sql_sample: String,
    pub execution_count: u64,
    pub total_elapsed_us: u64,
    pub min_elapsed_us: u64,
    pub max_elapsed_us: u64,
    pub total_rows: u64,
    pub last_execution_time: DateTime<Utc>,
}

/// Buffer pool and memory snapshot embedded in `HealthSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryStats {
    pub buffer_pool_pages: u64,
    pub buffer_pool_dirty_pages: u64,
    pub buffer_pool_hit_ratio: f64,
    pub memory_used_bytes: u64,
}

/// Structured live engine health summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub status: String,
    pub uptime_secs: u64,
    pub active_sessions: usize,
    pub active_requests: usize,
    pub active_connections: usize,
    pub total_queries: u64,
    pub total_errors: u64,
    pub memory: MemoryStats,
    pub captured_at: DateTime<Utc>,
}

struct DiagnosticsState {
    started_at: Instant,
    sessions: HashMap<i32, SessionInfo>,
    /// Sessões encerradas por KILL cuja conexão ainda não terminou o rollback: spid -> banco.
    killed: HashMap<i32, String>,
    requests: HashMap<(i32, u64), RequestInfo>,
    connections: HashMap<i32, ConnectionInfo>,
    query_stats: HashMap<u64, QueryStat>,
    total_queries: u64,
    total_errors: u64,
    memory: MemoryStats,
}

impl DiagnosticsState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            sessions: HashMap::new(),
            killed: HashMap::new(),
            requests: HashMap::new(),
            connections: HashMap::new(),
            query_stats: HashMap::new(),
            total_queries: 0,
            total_errors: 0,
            memory: MemoryStats::default(),
        }
    }
}

/// Thread-safe live diagnostics and DMV registry shared across the database engine.
#[derive(Clone)]
pub struct DiagnosticsRegistry {
    inner: Arc<RwLock<DiagnosticsState>>,
    /// Contador de KILL: conexões ociosas acordam e conferem se a própria sessão saiu do registro.
    kills: Arc<tokio::sync::watch::Sender<u64>>,
    /// Quantidade em `killed`; evita o lock na conferência feita a cada expressão avaliada.
    killed_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for DiagnosticsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagnosticsRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(DiagnosticsState::new())),
            kills: Arc::new(tokio::sync::watch::channel(0).0),
            killed_count: Arc::default(),
        }
    }

    /// Remove a sessão e avisa a conexão dona, que encerra o socket e desfaz a transação aberta.
    pub fn kill_session(&self, session_id: i32) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(session) = guard.sessions.remove(&session_id) {
                guard.killed.insert(session_id, session.database_name);
                self.killed_count.store(guard.killed.len(), std::sync::atomic::Ordering::SeqCst);
            }
            guard.connections.remove(&session_id);
            guard.requests.retain(|(sid, _), _| *sid != session_id);
        }
        self.kills.send_modify(|count| *count = count.wrapping_add(1));
    }

    /// A sessão recebeu KILL e a conexão dona ainda não terminou?
    pub fn is_killed(&self, session_id: i32) -> bool {
        self.killed_count.load(std::sync::atomic::Ordering::SeqCst) != 0
            && self.inner.read().is_ok_and(|guard| guard.killed.contains_key(&session_id))
    }

    /// Há sessão encerrada por KILL ainda desfazendo trabalho neste banco?
    pub fn killed_in_database(&self, database: &str) -> bool {
        self.inner.read().is_ok_and(|guard| guard.killed.values().any(|db| db.eq_ignore_ascii_case(database)))
    }

    pub fn subscribe_kills(&self) -> tokio::sync::watch::Receiver<u64> {
        self.kills.subscribe()
    }

    pub fn has_session(&self, session_id: i32) -> bool {
        self.inner.read().is_ok_and(|guard| guard.sessions.contains_key(&session_id))
    }

    // ---- Sessions ----

    pub fn register_session(&self, session: SessionInfo) {
        if let Ok(mut guard) = self.inner.write() {
            // KILL entre a criação da sessão e o fim do LOGIN7: o novo registro não a ressuscita.
            if !guard.killed.contains_key(&session.session_id) {
                guard.sessions.insert(session.session_id, session);
            }
        }
    }

    pub fn unregister_session(&self, session_id: i32) {
        if let Ok(mut guard) = self.inner.write() {
            guard.sessions.remove(&session_id);
            guard.killed.remove(&session_id);
            self.killed_count.store(guard.killed.len(), std::sync::atomic::Ordering::SeqCst);
            guard.connections.remove(&session_id);
            guard.requests.retain(|(sid, _), _| *sid != session_id);
        }
    }

    pub fn update_session_status(&self, session_id: i32, status: impl Into<String>) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(s) = guard.sessions.get_mut(&session_id) {
                s.status = status.into();
                s.last_request_start = Utc::now();
            }
        }
    }

    pub fn update_session_database(&self, session_id: i32, database_name: impl Into<String>) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(s) = guard.sessions.get_mut(&session_id) {
                s.database_name = database_name.into();
            }
        }
    }

    pub fn record_session_io(&self, session_id: i32, reads: u64, writes: u64, cpu_time_ms: u64) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(s) = guard.sessions.get_mut(&session_id) {
                s.reads = s.reads.saturating_add(reads);
                s.writes = s.writes.saturating_add(writes);
                s.cpu_time_ms = s.cpu_time_ms.saturating_add(cpu_time_ms);
            }
        }
    }

    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let mut out: Vec<SessionInfo> = guard.sessions.values().cloned().collect();
        out.sort_by_key(|s| s.session_id);
        out
    }

    // ---- Connections ----

    pub fn register_connection(&self, conn: ConnectionInfo) {
        if let Ok(mut guard) = self.inner.write() {
            guard.connections.insert(conn.session_id, conn);
        }
    }

    pub fn unregister_connection(&self, session_id: i32) {
        if let Ok(mut guard) = self.inner.write() {
            guard.connections.remove(&session_id);
        }
    }

    pub fn record_connection_io(&self, session_id: i32, reads: u64, writes: u64) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(c) = guard.connections.get_mut(&session_id) {
                c.num_reads = c.num_reads.saturating_add(reads);
                c.num_writes = c.num_writes.saturating_add(writes);
            }
        }
    }

    pub fn list_connections(&self) -> Vec<ConnectionInfo> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let mut out: Vec<ConnectionInfo> = guard.connections.values().cloned().collect();
        out.sort_by_key(|c| c.session_id);
        out
    }

    pub fn connection(&self, session_id: i32) -> Option<ConnectionInfo> {
        self.inner.read().ok()?.connections.get(&session_id).cloned()
    }

    // ---- Requests ----

    pub fn register_request(&self, req: RequestInfo) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(s) = guard.sessions.get_mut(&req.session_id) {
                s.status = "running".to_string();
                s.last_request_start = req.start_time;
            }
            guard.requests.insert((req.session_id, req.request_id), req);
        }
    }

    pub fn update_request_wait(
        &self,
        session_id: i32,
        request_id: u64,
        wait_type: Option<String>,
        blocking_session_id: Option<i32>,
    ) {
        if let Ok(mut guard) = self.inner.write() {
            if let Some(r) = guard.requests.get_mut(&(session_id, request_id)) {
                r.wait_type = wait_type;
                r.blocking_session_id = blocking_session_id;
                if r.wait_type.is_some() {
                    r.status = "suspended".to_string();
                }
            }
        }
    }

    pub fn unregister_request(&self, session_id: i32, request_id: u64) {
        if let Ok(mut guard) = self.inner.write() {
            guard.requests.remove(&(session_id, request_id));
            let has_other_req = guard.requests.keys().any(|(sid, _)| *sid == session_id);
            if !has_other_req {
                if let Some(s) = guard.sessions.get_mut(&session_id) {
                    s.status = "sleeping".to_string();
                }
            }
        }
    }

    pub fn list_requests(&self) -> Vec<RequestInfo> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let mut out: Vec<RequestInfo> = guard.requests.values().cloned().collect();
        out.sort_by_key(|r| (r.session_id, r.request_id));
        out
    }

    // ---- Query Stats (Query Store foundation) ----

    /// Records a completed query execution and returns its deterministic `sql_hash`.
    pub fn record_query_stat(
        &self,
        sql: &str,
        elapsed_us: u64,
        rows: u64,
        succeeded: bool,
    ) -> u64 {
        let normalized = normalize_sql(sql);
        let hash = fnv1a_64(normalized.as_bytes());
        let now = Utc::now();

        if let Ok(mut guard) = self.inner.write() {
            guard.total_queries = guard.total_queries.saturating_add(1);
            if !succeeded {
                guard.total_errors = guard.total_errors.saturating_add(1);
            }
            guard
                .query_stats
                .entry(hash)
                .and_modify(|stat| {
                    stat.execution_count = stat.execution_count.saturating_add(1);
                    stat.total_elapsed_us = stat.total_elapsed_us.saturating_add(elapsed_us);
                    if elapsed_us < stat.min_elapsed_us {
                        stat.min_elapsed_us = elapsed_us;
                    }
                    if elapsed_us > stat.max_elapsed_us {
                        stat.max_elapsed_us = elapsed_us;
                    }
                    stat.total_rows = stat.total_rows.saturating_add(rows);
                    stat.last_execution_time = now;
                })
                .or_insert_with(|| QueryStat {
                    sql_hash: hash,
                    sql_sample: truncate_sample(sql.trim(), 512),
                    execution_count: 1,
                    total_elapsed_us: elapsed_us,
                    min_elapsed_us: elapsed_us,
                    max_elapsed_us: elapsed_us,
                    total_rows: rows,
                    last_execution_time: now,
                });
        }
        hash
    }

    pub fn record_error(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.total_errors = guard.total_errors.saturating_add(1);
        }
    }

    pub fn list_query_stats(&self) -> Vec<QueryStat> {
        let Ok(guard) = self.inner.read() else {
            return Vec::new();
        };
        let mut out: Vec<QueryStat> = guard.query_stats.values().cloned().collect();
        out.sort_by(|a, b| {
            b.total_elapsed_us
                .cmp(&a.total_elapsed_us)
                .then_with(|| a.sql_hash.cmp(&b.sql_hash))
        });
        out
    }

    pub fn clear_query_stats(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.query_stats.clear();
        }
    }

    // ---- Memory & Health ----

    pub fn update_memory_stats(&self, stats: MemoryStats) {
        if let Ok(mut guard) = self.inner.write() {
            guard.memory = stats;
        }
    }

    pub fn health_snapshot(&self) -> HealthSnapshot {
        let Ok(guard) = self.inner.read() else {
            return HealthSnapshot {
                status: "degraded".to_string(),
                uptime_secs: 0,
                active_sessions: 0,
                active_requests: 0,
                active_connections: 0,
                total_queries: 0,
                total_errors: 0,
                memory: MemoryStats::default(),
                captured_at: Utc::now(),
            };
        };
        HealthSnapshot {
            status: "healthy".to_string(),
            uptime_secs: guard.started_at.elapsed().as_secs(),
            active_sessions: guard.sessions.len(),
            active_requests: guard.requests.len(),
            active_connections: guard.connections.len(),
            total_queries: guard.total_queries,
            total_errors: guard.total_errors,
            memory: guard.memory.clone(),
            captured_at: Utc::now(),
        }
    }

    // ---- DMV Table Generators ----

    /// Returns `(columns, rows)` for `sys.dm_exec_sessions`.
    pub fn dm_exec_sessions(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "session_id".into(),
            "login_time".into(),
            "host_name".into(),
            "program_name".into(),
            "host_process_id".into(),
            "client_version".into(),
            "client_interface_name".into(),
            "security_id".into(),
            "login_name".into(),
            "nt_domain".into(),
            "nt_user_name".into(),
            "status".into(),
            "context_info".into(),
            "cpu_time".into(),
            "memory_usage".into(),
            "total_scheduled_time".into(),
            "total_elapsed_time".into(),
            "endpoint_id".into(),
            "last_request_start_time".into(),
            "last_request_end_time".into(),
            "reads".into(),
            "writes".into(),
            "logical_reads".into(),
            "is_user_process".into(),
            "text_size".into(),
            "language".into(),
            "date_format".into(),
            "date_first".into(),
            "quoted_identifier".into(),
            "arithabort".into(),
            "ansi_null_dflt_on".into(),
            "ansi_defaults".into(),
            "ansi_warnings".into(),
            "ansi_padding".into(),
            "ansi_nulls".into(),
            "concat_null_yields_null".into(),
            "transaction_isolation_level".into(),
            "lock_timeout".into(),
            "deadlock_priority".into(),
            "row_count".into(),
            "prev_error".into(),
            "original_security_id".into(),
            "original_login_name".into(),
            "database_id".into(),
            "authenticating_database_id".into(),
            "open_transaction_count".into(),
            "database_name".into(),
            "client_net_address".into(),
        ];
        let rows = self
            .list_sessions()
            .into_iter()
            .map(|s| {
                let last_req = s.last_request_start.to_rfc3339();
                let original_login = s.login_name.clone();
                let cpu = s.cpu_time_ms.to_string();
                let reads = s.reads.to_string();
                vec![
                    s.session_id.to_string(),
                    s.login_time.to_rfc3339(),
                    s.host_name,
                    s.program_name,
                    "0".into(),
                    "7".into(),
                    "TDS".into(),
                    "0x01".into(),
                    s.login_name,
                    String::new(),
                    String::new(),
                    s.status,
                    "0x".into(),
                    cpu.clone(),
                    "2".into(),
                    cpu.clone(),
                    cpu,
                    "4".into(),
                    last_req.clone(),
                    last_req,
                    reads.clone(),
                    s.writes.to_string(),
                    reads,
                    "1".into(),
                    "2147483647".into(),
                    "us_english".into(),
                    "mdy".into(),
                    "7".into(),
                    "1".into(),
                    "1".into(),
                    "1".into(),
                    "0".into(),
                    "1".into(),
                    "1".into(),
                    "1".into(),
                    "1".into(),
                    "2".into(),
                    "-1".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "0x01".into(),
                    original_login,
                    "1".into(),
                    "1".into(),
                    "0".into(),
                    s.database_name,
                    s.client_addr,
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Returns `(columns, rows)` for `sys.dm_exec_requests`.
    pub fn dm_exec_requests(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "session_id".into(),
            "request_id".into(),
            "start_time".into(),
            "status".into(),
            "command".into(),
            "sql_text".into(),
            "sql_handle".into(),
            "database_id".into(),
            "database_name".into(),
            "user_id".into(),
            "connection_id".into(),
            "blocking_session_id".into(),
            "wait_type".into(),
            "wait_time".into(),
            "cpu_time".into(),
            "total_elapsed_time".into(),
            "reads".into(),
            "writes".into(),
            "logical_reads".into(),
            "transaction_isolation_level".into(),
            "lock_timeout".into(),
            "deadlock_priority".into(),
            "row_count".into(),
            "prev_error".into(),
            "open_transaction_count".into(),
        ];
        let conn_map: HashMap<i32, String> = self
            .list_connections()
            .into_iter()
            .map(|c| (c.session_id, c.connection_id_string()))
            .collect();
        let rows = self
            .list_requests()
            .into_iter()
            .map(|r| {
                let conn_id = conn_map
                    .get(&r.session_id)
                    .cloned()
                    .unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".into());
                vec![
                    r.session_id.to_string(),
                    r.request_id.to_string(),
                    r.start_time.to_rfc3339(),
                    r.status,
                    r.command,
                    r.sql_text,
                    "NULL".into(),
                    "1".into(),
                    r.database_name,
                    "1".into(),
                    conn_id,
                    r.blocking_session_id
                        .map(|b| b.to_string())
                        .unwrap_or_else(|| "0".into()),
                    r.wait_type.unwrap_or_else(|| "NULL".into()),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "2".into(),
                    "-1".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                    "0".into(),
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Returns `(columns, rows)` for `sys.dm_exec_connections`.
    pub fn dm_exec_connections(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "session_id".into(),
            "most_recent_session_id".into(),
            "connect_time".into(),
            "net_transport".into(),
            "protocol_type".into(),
            "protocol_version".into(),
            "endpoint_id".into(),
            "encrypt_option".into(),
            "auth_scheme".into(),
            "node_affinity".into(),
            "num_reads".into(),
            "num_writes".into(),
            "last_read".into(),
            "last_write".into(),
            "net_packet_size".into(),
            "client_net_address".into(),
            "client_tcp_port".into(),
            "local_net_address".into(),
            "local_tcp_port".into(),
            "connection_id".into(),
            "parent_connection_id".into(),
            "most_recent_sql_handle".into(),
        ];
        let rows = self
            .list_connections()
            .into_iter()
            .map(|c| {
                let conn_time = c.connect_time.to_rfc3339();
                let conn_id = c.connection_id_string();
                let endpoint = c.endpoint_id().to_string();
                let sid = c.session_id.to_string();
                vec![
                    sid.clone(),
                    sid,
                    conn_time.clone(),
                    "TCP".into(),
                    "TSQL".into(),
                    c.protocol_version,
                    endpoint,
                    if c.encrypt_option {
                        "TRUE".into()
                    } else {
                        "FALSE".into()
                    },
                    c.auth_scheme,
                    "0".into(),
                    c.num_reads.to_string(),
                    c.num_writes.to_string(),
                    conn_time.clone(),
                    conn_time,
                    "4096".into(),
                    c.client_net_address,
                    c.client_tcp_port.map_or_else(|| "NULL".into(), |port| port.to_string()),
                    c.local_net_address.unwrap_or_else(|| "NULL".into()),
                    if c.local_tcp_port == 0 { "NULL".into() } else { c.local_tcp_port.to_string() },
                    conn_id,
                    "NULL".into(),
                    "NULL".into(),
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Returns `(columns, rows)` for `sys.dm_exec_query_stats`.
    pub fn dm_exec_query_stats(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "sql_hash".into(),
            "sql_sample".into(),
            "execution_count".into(),
            "total_elapsed_time".into(),
            "min_elapsed_time".into(),
            "max_elapsed_time".into(),
            "avg_elapsed_time".into(),
            "total_rows".into(),
            "last_execution_time".into(),
        ];
        let rows = self
            .list_query_stats()
            .into_iter()
            // Client-tool metadata noise (SMO/SSMS probes of catalog views, SET/USE preludes) is not a user plan.
            .filter(|q| {
                let l = q.sql_sample.trim_start().to_ascii_lowercase();
                !(l.starts_with("set ")
                    || l.starts_with("use ")
                    || l.contains("sys.")
                    || l.contains("information_schema.")
                    || l.contains("serverproperty("))
            })
            .take(1000)
            .map(|q| {
                let avg = q.total_elapsed_us.checked_div(q.execution_count).unwrap_or(0);
                vec![
                    format!("0x{:016x}", q.sql_hash),
                    q.sql_sample,
                    q.execution_count.to_string(),
                    q.total_elapsed_us.to_string(),
                    q.min_elapsed_us.to_string(),
                    q.max_elapsed_us.to_string(),
                    avg.to_string(),
                    q.total_rows.to_string(),
                    q.last_execution_time.to_rfc3339(),
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Dispatches a DMV lookup by name (supports both `"sys.dm_exec_*"` and `"dm_exec_*"`, case-insensitive).
    pub fn query_dmv(&self, view_name: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
        let lower = view_name.trim().to_ascii_lowercase();
        let stripped = lower.strip_prefix("sys.").unwrap_or(&lower);
        match stripped {
            "dm_exec_sessions" => Some(self.dm_exec_sessions()),
            "dm_exec_requests" => Some(self.dm_exec_requests()),
            "dm_exec_connections" => Some(self.dm_exec_connections()),
            "dm_exec_query_stats" => Some(self.dm_exec_query_stats()),
            _ => None,
        }
    }
}

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

fn truncate_sample(sql: &str, max_chars: usize) -> String {
    if sql.chars().count() <= max_chars {
        sql.to_string()
    } else {
        sql.chars().take(max_chars).collect()
    }
}

/// Deterministic 64-bit FNV-1a hash (stable across platforms and runs).
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn format_guid(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_live_dmv_session_connection_request_lifecycle() {
        let reg = DiagnosticsRegistry::new();
        let now = Utc::now();

        reg.register_session(SessionInfo {
            session_id: 51,
            login_name: "sa".into(),
            host_name: "dev-mac".into(),
            program_name: "sqlcmd".into(),
            database_name: "master".into(),
            status: "sleeping".into(),
            login_time: now,
            last_request_start: now,
            reads: 0,
            writes: 0,
            cpu_time_ms: 0,
            client_addr: "127.0.0.1:54321".into(),
        });
        reg.register_connection(ConnectionInfo {
            session_id: 51,
            client_net_address: "127.0.0.1".into(),
            client_tcp_port: Some(41234),
            local_net_address: Some("127.0.0.1".into()),
            local_tcp_port: 1433,
            protocol_version: "7.4".into(),
            encrypt_option: true,
            connect_time: now,
            num_reads: 1,
            num_writes: 1,
            auth_scheme: "SQL".into(),
        });
        reg.register_request(RequestInfo {
            session_id: 51,
            request_id: 1,
            command: "SELECT".into(),
            sql_text: "SELECT * FROM dbo.Users".into(),
            status: "running".into(),
            start_time: now,
            wait_type: None,
            blocking_session_id: None,
            database_name: "master".into(),
        });

        reg.record_session_io(51, 10, 2, 15);
        reg.record_connection_io(51, 5, 3);
        reg.update_request_wait(51, 1, Some("LCK_M_S".into()), Some(52));

        let col_val = |cols: &[String], row: &[String], name: &str| -> String {
            let idx = cols
                .iter()
                .position(|c| c == name)
                .unwrap_or_else(|| panic!("missing column '{}'", name));
            row[idx].clone()
        };

        let (s_cols, s_rows) = reg.query_dmv("sys.dm_exec_sessions").unwrap();
        assert_eq!(s_rows.len(), 1);
        assert_eq!(s_cols.len(), s_rows[0].len());
        assert_eq!(col_val(&s_cols, &s_rows[0], "session_id"), "51");
        assert_eq!(col_val(&s_cols, &s_rows[0], "status"), "running");
        assert_eq!(col_val(&s_cols, &s_rows[0], "reads"), "10");
        assert_eq!(col_val(&s_cols, &s_rows[0], "endpoint_id"), "4");
        assert_eq!(col_val(&s_cols, &s_rows[0], "is_user_process"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "database_id"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "quoted_identifier"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "ansi_nulls"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "arithabort"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "ansi_padding"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "ansi_warnings"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "concat_null_yields_null"), "1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "transaction_isolation_level"), "2");
        assert_eq!(col_val(&s_cols, &s_rows[0], "lock_timeout"), "-1");
        assert_eq!(col_val(&s_cols, &s_rows[0], "deadlock_priority"), "0");
        assert_eq!(col_val(&s_cols, &s_rows[0], "language"), "us_english");
        assert_eq!(col_val(&s_cols, &s_rows[0], "date_format"), "mdy");
        assert_eq!(col_val(&s_cols, &s_rows[0], "date_first"), "7");
        assert_eq!(col_val(&s_cols, &s_rows[0], "text_size"), "2147483647");
        assert_eq!(col_val(&s_cols, &s_rows[0], "original_login_name"), "sa");
        assert_eq!(col_val(&s_cols, &s_rows[0], "open_transaction_count"), "0");

        let (r_cols, r_rows) = reg.query_dmv("sys.dm_exec_requests").unwrap();
        assert_eq!(r_rows.len(), 1);
        assert_eq!(r_cols.len(), r_rows[0].len());
        assert_eq!(col_val(&r_cols, &r_rows[0], "status"), "suspended");
        assert_eq!(col_val(&r_cols, &r_rows[0], "wait_type"), "LCK_M_S");
        assert_eq!(col_val(&r_cols, &r_rows[0], "blocking_session_id"), "52");

        let (c_cols, c_rows) = reg.query_dmv("sys.dm_exec_connections").unwrap();
        assert_eq!(c_rows.len(), 1);
        assert_eq!(c_cols.len(), c_rows[0].len());
        assert_eq!(col_val(&c_cols, &c_rows[0], "session_id"), "51");
        assert_eq!(col_val(&c_cols, &c_rows[0], "most_recent_session_id"), "51");
        assert_eq!(col_val(&c_cols, &c_rows[0], "net_transport"), "TCP");
        assert_eq!(col_val(&c_cols, &c_rows[0], "protocol_type"), "TSQL");
        assert_eq!(col_val(&c_cols, &c_rows[0], "protocol_version"), "7.4");
        assert_eq!(col_val(&c_cols, &c_rows[0], "endpoint_id"), "4");
        assert_eq!(col_val(&c_cols, &c_rows[0], "encrypt_option"), "TRUE");
        assert_eq!(col_val(&c_cols, &c_rows[0], "auth_scheme"), "SQL");
        assert_eq!(col_val(&c_cols, &c_rows[0], "node_affinity"), "0");
        assert_eq!(col_val(&c_cols, &c_rows[0], "num_reads"), "6");
        assert_eq!(col_val(&c_cols, &c_rows[0], "num_writes"), "4");
        assert_eq!(col_val(&c_cols, &c_rows[0], "net_packet_size"), "4096");
        assert_eq!(col_val(&c_cols, &c_rows[0], "client_net_address"), "127.0.0.1");
        assert_eq!(col_val(&c_cols, &c_rows[0], "client_tcp_port"), "41234");
        assert_eq!(col_val(&c_cols, &c_rows[0], "local_net_address"), "127.0.0.1");
        assert_eq!(col_val(&c_cols, &c_rows[0], "local_tcp_port"), "1433");
        assert_eq!(col_val(&c_cols, &c_rows[0], "connection_id").len(), 36);
        assert_eq!(col_val(&c_cols, &c_rows[0], "parent_connection_id"), "NULL");
        assert_eq!(col_val(&c_cols, &c_rows[0], "most_recent_sql_handle"), "NULL");

        reg.unregister_request(51, 1);
        assert!(reg.list_requests().is_empty());
        assert_eq!(reg.list_sessions()[0].status, "sleeping");

        reg.unregister_session(51);
        assert!(reg.list_sessions().is_empty());
        assert!(reg.list_connections().is_empty());
    }

    #[test]
    fn test_query_stats_aggregation_and_health_snapshot() {
        let reg = DiagnosticsRegistry::new();
        let h1 = reg.record_query_stat("SELECT  * FROM  dbo.Orders", 500, 10, true);
        let h2 = reg.record_query_stat("select * from dbo.Orders", 1500, 25, true);
        assert_eq!(h1, h2);

        reg.record_query_stat("UPDATE dbo.Orders SET status = 1", 200, 0, false);

        let (q_cols, q_rows) = reg.query_dmv("sys.dm_exec_query_stats").unwrap();
        assert_eq!(q_cols[2], "execution_count");
        assert_eq!(q_rows.len(), 2);
        // Sorted by total_elapsed_us descending: SELECT has 2000us > UPDATE 200us
        assert_eq!(q_rows[0][2], "2");
        assert_eq!(q_rows[0][3], "2000");
        assert_eq!(q_rows[0][4], "500");
        assert_eq!(q_rows[0][5], "1500");
        assert_eq!(q_rows[0][6], "1000");
        assert_eq!(q_rows[0][7], "35");

        reg.update_memory_stats(MemoryStats {
            buffer_pool_pages: 128,
            buffer_pool_dirty_pages: 4,
            buffer_pool_hit_ratio: 0.98,
            memory_used_bytes: 128 * 8192,
        });

        let health = reg.health_snapshot();
        assert_eq!(health.status, "healthy");
        assert_eq!(health.total_queries, 3);
        assert_eq!(health.total_errors, 1);
        assert_eq!(health.memory.buffer_pool_pages, 128);
        assert!(serde_json::to_string(&health).is_ok());
    }

    #[test]
    fn test_concurrent_registry_updates() {
        let reg = DiagnosticsRegistry::new();
        let mut handles = Vec::new();
        for tid in 0..4 {
            let r = reg.clone();
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    let spid = 100 + tid * 100 + i;
                    let now = Utc::now();
                    r.register_session(SessionInfo {
                        session_id: spid,
                        login_name: "app".into(),
                        host_name: "worker".into(),
                        program_name: "test".into(),
                        database_name: "master".into(),
                        status: "running".into(),
                        login_time: now,
                        last_request_start: now,
                        reads: 1,
                        writes: 0,
                        cpu_time_ms: 1,
                        client_addr: "127.0.0.1".into(),
                    });
                    r.record_query_stat("SELECT 1", 100, 1, true);
                    r.unregister_session(spid);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(reg.list_sessions().is_empty());
        assert_eq!(reg.health_snapshot().total_queries, 100);
        assert_eq!(reg.list_query_stats()[0].execution_count, 100);
    }

    #[test]
    fn test_dmv_dispatch_edge_cases_and_clear() {
        let reg = DiagnosticsRegistry::new();
        assert!(reg.query_dmv("sys.dm_nonexistent").is_none());
        assert!(reg.query_dmv("DM_EXEC_SESSIONS").is_some());
        assert!(reg.query_dmv("SYS.DM_EXEC_QUERY_STATS").is_some());

        let now = Utc::now();
        reg.register_session(SessionInfo {
            session_id: 77,
            login_name: "sa".into(),
            host_name: "host".into(),
            program_name: "app".into(),
            database_name: "master".into(),
            status: "sleeping".into(),
            login_time: now,
            last_request_start: now,
            reads: 0,
            writes: 0,
            cpu_time_ms: 0,
            client_addr: "127.0.0.1".into(),
        });
        reg.update_session_database(77, "salesdb");
        reg.update_session_status(77, "dormant");
        let sessions = reg.list_sessions();
        assert_eq!(sessions[0].database_name, "salesdb");
        assert_eq!(sessions[0].status, "dormant");

        reg.record_query_stat("SELECT 42", 120, 1, true);
        reg.record_error();
        assert_eq!(reg.list_query_stats().len(), 1);
        assert_eq!(reg.health_snapshot().total_errors, 1);

        reg.clear_query_stats();
        assert!(reg.list_query_stats().is_empty());
    }
}
