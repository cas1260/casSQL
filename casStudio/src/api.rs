//! Rotas `/api/*` (README, "API HTTP"): conexoes, execucao, jobs, arquivos, configuracoes, segredos, inicializacao.

use crate::exec::{self, Job, Opts};
use crate::http::{Req, Resp};
use crate::store::{self, Store};
use crate::tds::{self, Conn, Creds};
use crate::{batches, planapi};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Notify};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
type EntraAttempts = Mutex<HashMap<String, Option<oneshot::Sender<()>>>>;

#[derive(Default)]
pub struct Pending {
    pub files: Vec<Value>,
    pub connect: Option<Value>,
}

pub struct App {
    pub store: Store,
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    entra_attempts: EntraAttempts,
    next_conn: AtomicU64,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    next_job: AtomicU64,
    pub pending: Mutex<Pending>,
    pub bye_at: Mutex<Option<Instant>>,
    seen: std::sync::atomic::AtomicBool,
    pub quit: Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ------------------------------------------------------------------ entrada JSON

fn s_(b: &Value, k: &str) -> String {
    b.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}
fn opt_s(b: &Value, k: &str) -> Option<String> {
    b.get(k).and_then(Value::as_str).map(str::to_string)
}
fn u_(b: &Value, k: &str, d: u64) -> u64 {
    b.get(k).and_then(Value::as_u64).unwrap_or(d)
}
fn bool_(b: &Value, k: &str) -> bool {
    b.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn need_s(b: &Value, k: &str) -> Result<String> {
    match b.get(k).and_then(Value::as_str) {
        Some(s) => Ok(s.to_string()),
        None => bail!("Parâmetro obrigatório ausente: {k}"),
    }
}

/// Executa trabalho de arquivo/CPU fora do executor async.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| anyhow!("falha interna: {e}"))?
}

impl App {
    pub fn new(store: Store) -> Arc<App> {
        Arc::new(App {
            store,
            conns: Mutex::new(HashMap::new()),
            entra_attempts: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
            pending: Mutex::new(Pending::default()),
            bye_at: Mutex::new(None),
            seen: std::sync::atomic::AtomicBool::new(false),
            quit: Notify::new(),
        })
    }

    pub fn conn(&self, b: &Value) -> Result<Arc<Conn>> {
        let id = b.get("conn").and_then(Value::as_u64).ok_or_else(|| anyhow!("Parâmetro obrigatório ausente: conn"))?;
        lock(&self.conns).get(&id).cloned().ok_or_else(|| anyhow!("Conexão {id} não encontrada. Conecte-se novamente."))
    }

    /// A UI ja fez alguma requisicao de API.
    pub fn touched(&self) -> bool {
        self.seen.load(SeqCst)
    }

    /// Mantem vivas as conexoes ociosas (o casSQL fecha as ociosas apos 600 s). Chamado a cada ~30 s.
    pub fn keepalive(&self) {
        let due: Vec<Arc<Conn>> = lock(&self.conns).values().filter(|c| !c.dead.load(SeqCst) && !c.active.load(SeqCst)
            // O método interativo renova só no próximo pedido do usuário, para não abrir o navegador em segundo plano.
            && (c.idle_for() >= exec::KEEPALIVE_AFTER || (c.entra_renewal_due()
                && tds::AuthMethod::parse(&c.creds.auth_method).is_ok_and(|m| m != tds::AuthMethod::EntraInteractive))))
            .cloned().collect();
        for c in due {
            tokio::spawn(exec::keepalive(c));
        }
    }

    /// Remove jobs terminados ha mais de 10 minutos.
    pub fn sweep_jobs(&self) {
        lock(&self.jobs).retain(|_, j| lock(&j.finished_at).is_none_or(|t| t.elapsed() < Duration::from_secs(600)));
    }

    // ------------------------------------------------------------ conexao

    async fn connect(&self, b: &Value) -> Result<Value> {
        let Some(attempt) = b.get("entra_attempt").and_then(Value::as_str) else {
            return self.open_connection(b).await;
        };
        if attempt.len() != 36 || !attempt.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            || !tds::AuthMethod::parse(b.get("auth_method").and_then(Value::as_str).unwrap_or(""))?.is_entra()
        {
            bail!("Tentativa de logon Microsoft Entra inválida.");
        }
        let (send, cancel) = oneshot::channel();
        {
            let mut attempts = lock(&self.entra_attempts);
            if attempts.len() >= 16 || attempts.contains_key(attempt) {
                bail!("Já há uma tentativa Microsoft Entra em andamento ou o limite foi atingido.");
            }
            attempts.insert(attempt.into(), Some(send));
        }
        struct Attempt<'a> { active: &'a EntraAttempts, id: &'a str }
        impl Drop for Attempt<'_> {
            fn drop(&mut self) { lock(self.active).remove(self.id); }
        }
        let _attempt = Attempt { active: &self.entra_attempts, id: attempt };
        tokio::select! {
            biased;
            _ = cancel => Err(anyhow!("Autenticação Microsoft Entra cancelada.")),
            result = self.open_connection(b) => result,
        }
    }

    async fn open_connection(&self, b: &Value) -> Result<Value> {
        let mut c = if let Some(like) = b.get("like").filter(|v| !v.is_null()) {
            if b.get("entra_attempt").is_some() {
                bail!("Uma tentativa Microsoft Entra exige configuração própria de conexão.");
            }
            let base = self.conn(&json!({"conn": like}))?;
            let mut c = base.creds.clone();
            if let Some(d) = opt_s(b, "database").filter(|d| !d.is_empty()) {
                c.database = d;
            }
            if let Some(a) = opt_s(b, "app_name").filter(|a| !a.is_empty()) {
                c.app_name = a;
            }
            c
        } else {
            let host = s_(b, "host").trim().to_string();
            if host.is_empty() {
                bail!("Informe o nome do servidor.");
            }
            let auth_method = match b.get("auth_method") {
                None => "sql".to_string(),
                Some(Value::String(method)) => method.clone(),
                Some(_) => bail!("Método de autenticação inválido."),
            };
            let auth = tds::AuthMethod::parse(&auth_method)?;
            Creds {
                host,
                port: u_(b, "port", 1433).clamp(1, 65535) as u16,
                user: if auth == tds::AuthMethod::Windows { String::new() } else { s_(b, "user") },
                password: if matches!(auth, tds::AuthMethod::Sql | tds::AuthMethod::EntraPassword | tds::AuthMethod::EntraServicePrincipal) {
                    s_(b, "password")
                } else { String::new() },
                // vazio: o servidor aplica o DEFAULT_DATABASE do logon
                database: opt_s(b, "database").unwrap_or_default(),
                encrypt: opt_s(b, "encrypt").unwrap_or_else(|| "off".into()),
                trust_cert: bool_(b, "trust_cert"),
                ca_cert: s_(b, "ca_cert"),
                app_name: opt_s(b, "app_name").filter(|a| !a.is_empty()).unwrap_or_else(|| "cas Management Studio".into()),
                timeout_s: u_(b, "timeout_s", 15),
                auth_method,
            }
        };
        if tds::AuthMethod::parse(&c.auth_method)? != tds::AuthMethod::Sql {
            c.encrypt = "strict".into();
        } else if !c.encrypt.eq_ignore_ascii_case("strict") {
            c.encrypt = "off".into();
        }
        let id = self.next_conn.fetch_add(1, SeqCst);
        let conn = tds::open(&c, id).await?;

        let job = Job::new(id);
        let sql = "SELECT @@SPID, @@SERVERNAME, @@VERSION, CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(128)), \
                   CAST(SERVERPROPERTY('Edition') AS NVARCHAR(128)), CAST(SERVERPROPERTY('EngineEdition') AS INT), SUSER_SNAME(), DB_NAME()";
        if tds::AuthMethod::parse(&c.auth_method)?.is_entra() {
            let seconds = if c.timeout_s == 0 { 15 } else { c.timeout_s.min(600) };
            tokio::time::timeout(Duration::from_secs(seconds), exec::run(conn.clone(), sql.into(), Opts::default(), job.clone()))
                .await.map_err(|_| anyhow!("Tempo limite ao ler as propriedades do servidor."))?;
        } else {
            exec::run(conn.clone(), sql.into(), Opts::default(), job.clone()).await;
        }
        let row = first_row(&job);
        let g = |i: usize| row.as_ref().and_then(|r| r.get(i).cloned().flatten()).unwrap_or_default();
        let database = {
            let s = conn.session.lock().await;
            s.database.clone()
        };
        let info = tds::Info {
            spid: g(0).parse().unwrap_or(0),
            server: g(1),
            version: g(2),
            product_version: g(3),
            edition: g(4),
            engine_edition: g(5).parse().unwrap_or(0),
            login: g(6),
            packet_size: conn.info.read().map(|i| i.packet_size).unwrap_or(4096),
        };
        if row.is_none() {
            let why = job.with_messages().into_iter().find(|m| m["kind"] == "error").map(|m| m["text"].as_str().unwrap_or("").to_string()).unwrap_or_default();
            bail!("Conectado, mas não foi possível ler as propriedades do servidor. {why}");
        }
        *conn.info.write().unwrap_or_else(|e| e.into_inner()) = info.clone();
        lock(&self.conns).insert(id, conn);
        Ok(json!({
            "conn": id, "spid": info.spid, "database": database, "server": info.server, "version": info.version,
            "product_version": info.product_version, "edition": info.edition, "engine_edition": info.engine_edition,
            "login": info.login, "host": c.host, "port": c.port, "packet_size": info.packet_size, "encrypt": c.encrypt,
        }))
    }

    fn opts(b: &Value) -> Opts {
        Opts {
            max_rows: u_(b, "max_rows", 100_000).max(1) as usize,
            timeout_s: u_(b, "timeout_s", 0),
            line_offset: u_(b, "line_offset", 0) as usize,
            db: opt_s(b, "db").filter(|d| !d.is_empty()),
        }
    }

    async fn exec(&self, b: &Value) -> Result<Value> {
        let conn = self.conn(b)?;
        let sql = need_s(b, "sql")?;
        let job = Job::new(conn.id);
        exec::run(conn, sql, Self::opts(b), job.clone()).await;
        Ok(job.response())
    }

    async fn query(&self, b: &Value) -> Result<Value> {
        let conn = self.conn(b)?;
        let sql = need_s(b, "sql")?;
        let id = format!("j{}", self.next_job.fetch_add(1, SeqCst));
        let job = Job::new(conn.id);
        {
            let mut jobs = lock(&self.jobs);
            // um novo /api/query na mesma conexao descarta os jobs antigos ja terminados
            jobs.retain(|_, j| j.conn != conn.id || lock(&j.finished_at).is_none());
            jobs.insert(id.clone(), job.clone());
        }
        let opts = Self::opts(b);
        tokio::spawn(exec::run(conn, sql, opts, job));
        Ok(json!({"job": id}))
    }

    async fn poll(&self, b: &Value) -> Result<Value> {
        let id = need_s(b, "job")?;
        let job = lock(&self.jobs).get(&id).cloned().ok_or_else(|| anyhow!("Job {id} não encontrado (expirou ou foi substituído)."))?;
        let wait = Duration::from_millis(u_(b, "wait_ms", 400).min(30_000));
        let cur = b.get("cursor").cloned().unwrap_or(Value::Null);
        let t0 = Instant::now();
        loop {
            let notified = job.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (out, empty) = job.delta(&cur);
            let el = t0.elapsed();
            let done = out["done"] == true;
            // entrega em lotes: com dados, espera ate 100 ms para juntar mais linhas
            if done || (!empty && el >= Duration::from_millis(100)) || el >= wait {
                return Ok(out);
            }
            let limit = if empty { wait } else { Duration::from_millis(100) };
            let _ = tokio::time::timeout(limit.saturating_sub(el).max(Duration::from_millis(1)), notified).await;
        }
    }

    // ------------------------------------------------------------ parse

    async fn parse(&self, b: &Value) -> Result<Value> {
        let sql = s_(b, "sql");
        let offset = u_(b, "line_offset", 0) as usize;
        let (tx, rx) = tokio::sync::oneshot::channel();
        // pilha grande: o parser e recursivo
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                let _ = tx.send(parse_script(&sql, offset));
            })
            .map_err(|e| anyhow!("não foi possível iniciar a análise: {e}"))?;
        let errors = rx.await.map_err(|_| anyhow!("falha interna ao analisar o texto"))?;
        Ok(json!({"valid": errors.is_empty(), "errors": errors}))
    }

    // ------------------------------------------------------------ plano

    async fn plan(&self, b: &Value) -> Result<Value> {
        let conn = self.conn(b)?;
        let sql = need_s(b, "sql")?;
        let actual: Option<Vec<u64>> = b.get("actual_rows").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect());
        planapi::plan(&conn, &sql, opt_s(b, "db").filter(|d| !d.is_empty()), actual).await
    }

    // ------------------------------------------------------------ inicializacao

    fn startup(&self) -> Value {
        let mut p = lock(&self.pending);
        let files = std::mem::take(&mut p.files);
        let connect = p.connect.take();
        let info = cassql_platform::PlatformInfo::current();
        let entra_methods: Vec<_> = ["entra_interactive", "entra_password", "entra_integrated", "entra_service_principal",
            "entra_managed_identity", "entra_default"].into_iter()
            .filter(|method| tds::AuthMethod::parse(method).is_ok_and(tds::AuthMethod::entra_available)).collect();
        json!({
            "files": files, "connect": connect, "version": VERSION, "os": info.os, "arch": info.arch,
            "hostname": info.hostname, "home": store::home_dir().to_string_lossy(), "config_dir": self.store.dir.to_string_lossy(),
            "entra_methods": entra_methods,
        })
    }

    pub fn queue_files(&self, paths: &[String]) -> Vec<String> {
        let mut errs = Vec::new();
        for p in paths {
            let abs = match std::path::absolute(p) {
                Ok(a) => a,
                Err(e) => {
                    errs.push(format!("{p}: {e}"));
                    continue;
                }
            };
            match store::fs_read(&abs.to_string_lossy()) {
                Ok(v) => {
                    let path = v["path"].as_str().unwrap_or("").to_string();
                    let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    lock(&self.pending).files.push(json!({"name": name, "path": path, "text": v["text"]}));
                }
                Err(e) => errs.push(format!("{p}: {e}")),
            }
        }
        errs
    }
}

impl Job {
    pub fn with_messages(&self) -> Vec<Value> {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).messages.clone()
    }
}

fn first_row(job: &Job) -> Option<Vec<Option<String>>> {
    let s = job.st.lock().unwrap_or_else(|e| e.into_inner());
    s.results.first().and_then(|r| r.rows.first().cloned())
}

/// Analisa o script lote a lote com o parser do casSQL; erros com linha absoluta no editor.
pub fn parse_script(sql: &str, line_offset: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, b) in batches::split(sql).iter().enumerate() {
        let lead = b.text.len() - b.text.trim_start().len();
        let skipped = b.text[..lead].matches('\n').count();
        let text = b.text.trim().to_string();
        cassql_sql_lexer::reset_error_line();
        cassql_sql_lexer::set_line_base(skipped);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cassql_sql_parser::parse_sql(&text)));
        cassql_sql_lexer::set_line_base(0);
        let line = cassql_sql_lexer::take_error_line();
        let (number, message) = match r {
            Ok(Ok(_)) => continue,
            Ok(Err(cassql_core::CasError::Sql { number, message })) => (number, message),
            Ok(Err(e)) => (102, e.to_string()),
            Err(_) => (102, "Incorrect syntax: internal parser error.".to_string()),
        };
        let line = line.unwrap_or(skipped + 1).max(1);
        out.push(json!({
            "batch": i + 1, "line": line, "abs_line": line_offset + b.start_line + line - 1, "number": number, "message": message,
        }));
    }
    out
}

// ------------------------------------------------------------------ roteador

fn fail(e: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": crate::i18n::tr(&e.to_string())})
}

fn merge(v: Value) -> Value {
    let mut m: Map<String, Value> = match v {
        Value::Object(m) => m,
        Value::Null => Map::new(),
        other => {
            let mut m = Map::new();
            m.insert("value".into(), other);
            m
        }
    };
    m.insert("ok".into(), Value::Bool(true));
    Value::Object(m)
}

pub async fn handle(app: Arc<App>, req: Req) -> Resp {
    let route = req.path.strip_prefix("/api/").unwrap_or("").to_string();
    // qualquer requisicao cancela o "janela fechada" pendente (recarregar a pagina nao encerra o processo)
    app.seen.store(true, SeqCst);
    if route != "bye" {
        *lock(&app.bye_at) = None;
    }
    let body: Value = if req.body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return Resp::json(&fail(format!("JSON inválido: {e}"))),
        }
    };
    let res = route_call(&app, &route, &body).await;
    Resp::json(&match res {
        Ok(v) => merge(v),
        Err(e) => fail(e),
    })
}

async fn route_call(app: &Arc<App>, route: &str, b: &Value) -> Result<Value> {
    let str_ = |k: &str| need_s(b, k);
    match route {
        "connect" => app.connect(b).await,
        "connect/cancel" => {
            let id = str_("entra_attempt")?;
            let mut attempts = lock(&app.entra_attempts);
            if let Some(cancel) = attempts.get_mut(&id).and_then(Option::take) {
                let _ = cancel.send(());
            }
            Ok(json!({}))
        }
        "disconnect" => {
            if let Some(id) = b.get("conn").and_then(Value::as_u64) {
                let c = lock(&app.conns).remove(&id);
                if let Some(c) = c {
                    c.dead.store(true, SeqCst);
                    c.cancel().await;
                }
                lock(&app.jobs).retain(|_, j| j.conn != id);
            }
            Ok(json!({}))
        }
        "exec" => app.exec(b).await,
        "query" => app.query(b).await,
        "poll" => app.poll(b).await,
        "cancel" => {
            let c = app.conn(b)?;
            if !c.cancel().await {
                tokio::time::sleep(Duration::from_millis(60)).await;
                c.cancel().await;
            }
            Ok(json!({}))
        }
        "parse" => app.parse(b).await,
        "plan" => app.plan(b).await,
        "fs/list" => {
            let p = s_(b, "path");
            blocking(move || store::fs_list(&p)).await
        }
        "fs/read" => {
            let p = str_("path")?;
            blocking(move || store::fs_read(&p)).await
        }
        "fs/write" => {
            let (p, t) = (str_("path")?, str_("text")?);
            blocking(move || store::fs_write(&p, &t)).await
        }
        "fs/mkdir" => {
            let p = str_("path")?;
            blocking(move || store::fs_mkdir(&p)).await
        }
        "fs/rename" => {
            let (f, t) = (str_("from")?, str_("to")?);
            blocking(move || store::fs_rename(&f, &t)).await
        }
        "fs/delete" => {
            let p = str_("path")?;
            blocking(move || store::fs_delete(&p)).await?;
            Ok(json!({}))
        }
        "settings/get" => {
            let st = Store::new(app.store.dir.clone());
            let s = blocking(move || st.get_settings()).await?;
            Ok(json!({"settings": s, "path": app.store.settings_path().to_string_lossy()}))
        }
        "settings/put" => {
            let s = b.get("settings").cloned().ok_or_else(|| anyhow!("Parâmetro obrigatório ausente: settings"))?;
            let st = Store::new(app.store.dir.clone());
            blocking(move || st.put_settings(&s)).await?;
            Ok(json!({}))
        }
        "secret/get" => {
            let (st, k) = (Store::new(app.store.dir.clone()), str_("key")?);
            Ok(json!({"value": blocking(move || st.secret_get(&k)).await?}))
        }
        "secret/put" => {
            let (st, k) = (Store::new(app.store.dir.clone()), str_("key")?);
            let v = b.get("value").cloned().unwrap_or(Value::Null);
            blocking(move || st.secret_put(&k, &v)).await?;
            Ok(json!({}))
        }
        "startup" => Ok(app.startup()),
        "open-files" => {
            let files: Vec<String> = b.get("files").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
            let errs = app.queue_files(&files);
            if let Some(c) = b.get("connect").filter(|c| c.is_object()) {
                lock(&app.pending).connect = Some(c.clone());
            }
            Ok(json!({"errors": errs}))
        }
        "ping" => Ok(json!({"version": VERSION})),
        "bye" => {
            *lock(&app.bye_at) = Some(Instant::now());
            Ok(json!({}))
        }
        "quit" => {
            let a = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                a.quit.notify_one();
            });
            Ok(json!({}))
        }
        other => Err(anyhow!("Rota desconhecida: /api/{other}")),
    }
}
