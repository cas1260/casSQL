//! Execucao de scripts: lotes `GO [n]`, resultados incrementais, mensagens, cancelamento e estatisticas.
//! `/api/exec` e `/api/query` usam o mesmo `run`; o que muda e quem espera pelo `Job`.

use crate::batches;
use crate::tds::{self, Conn, IoLost, Session, LOST_MSG};
use crate::tdsdata::{Column, Env, ServerMsg, Tok};
use cassql_tds::{encode_all_headers, PacketType, DONE_ATTN, DONE_COUNT, TOKEN_DONEPROC};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub type Row = Vec<Option<String>>;

pub struct ResultSet {
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
    pub truncated: bool,
    pub batch: u32,
}

#[derive(Default)]
pub struct JobState {
    pub results: Vec<ResultSet>,
    pub messages: Vec<Value>,
    pub done: bool,
    pub elapsed_ms: u64,
    pub database: String,
    pub in_txn: bool,
    pub stats: Option<Value>,
    pub cancelled: bool,
    pub has_errors: bool,
    /// spid novo, quando a conexao foi restabelecida durante a requisicao.
    pub spid: Option<i64>,
}

pub struct Job {
    pub conn: u64,
    pub st: Mutex<JobState>,
    pub notify: Notify,
    pub finished_at: Mutex<Option<Instant>>,
}

pub struct Opts {
    pub max_rows: usize,
    pub timeout_s: u64,
    pub line_offset: usize,
    pub db: Option<String>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { max_rows: 100_000, timeout_s: 0, line_offset: 0, db: None }
    }
}

/// Conexoes ociosas ha mais que isto recebem um `SELECT 1` (o casSQL fecha ociosas apos 600 s).
pub const KEEPALIVE_AFTER: Duration = Duration::from_secs(240);
const TXN_LOST: &str = " A transação aberta foi perdida.";

impl Job {
    pub fn new(conn: u64) -> Arc<Job> {
        Arc::new(Job { conn, st: Mutex::new(JobState::default()), notify: Notify::new(), finished_at: Mutex::new(None) })
    }

    fn with<R>(&self, f: impl FnOnce(&mut JobState) -> R) -> R {
        f(&mut self.st.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn push_msg(&self, m: Value) {
        self.with(|s| {
            if m["kind"] == "error" {
                s.has_errors = true;
            }
            s.messages.push(m);
        });
        self.notify.notify_waiters();
    }

    /// `Response` completo (README).
    pub fn response(&self) -> Value {
        self.with(|s| {
            let mut o = json!({
                "results": s.results.iter().map(|r| json!({
                    "columns": r.columns.iter().map(Column::json).collect::<Vec<_>>(),
                    "rows": r.rows, "truncated": r.truncated, "batch": r.batch,
                })).collect::<Vec<_>>(),
                "messages": s.messages, "database": s.database, "in_transaction": s.in_txn,
                "elapsed_ms": s.elapsed_ms, "stats": s.stats, "cancelled": s.cancelled, "has_errors": s.has_errors,
            });
            if let Some(sp) = s.spid {
                o["spid"] = json!(sp);
            }
            o
        })
    }

    /// O que chegou desde `cursor` (`{r,row,m,c,t}`): ver `/api/poll`.
    pub fn delta(&self, cur: &Value) -> (Value, bool) {
        let g = |k: &str| cur.get(k).and_then(Value::as_u64).unwrap_or(0) as usize;
        let (r0, row0, m0) = (g("r"), g("row"), g("m"));
        let (cols_sent, trunc_sent) = (g("c") != 0, g("t") != 0);
        self.with(|s| {
            let mut results = Vec::new();
            let (mut nr, mut nrow, mut nc, mut nt) = (r0, row0, cols_sent, trunc_sent);
            for i in r0..s.results.len() {
                let res = &s.results[i];
                let (start, sent_c, sent_t) = if i == r0 { (row0.min(res.rows.len()), cols_sent, trunc_sent) } else { (0, false, false) };
                let rows = &res.rows[start..];
                let send_t = res.truncated && !sent_t;
                if !sent_c || !rows.is_empty() || send_t {
                    let mut o = json!({"index": i, "rows": rows, "truncated": res.truncated, "batch": res.batch});
                    if !sent_c {
                        o["columns"] = Value::Array(res.columns.iter().map(Column::json).collect());
                    }
                    results.push(o);
                }
                nr = i;
                nrow = res.rows.len();
                nc = true;
                nt = res.truncated;
            }
            let messages: Vec<Value> = s.messages.iter().skip(m0).cloned().collect();
            let cursor = json!({"r": nr, "row": nrow, "m": s.messages.len(), "c": nc as u8, "t": nt as u8});
            let mut out = json!({"results": results, "messages": messages, "cursor": cursor, "done": s.done,
                "elapsed_ms": s.elapsed_ms, "database": s.database, "in_transaction": s.in_txn});
            if let Some(sp) = s.spid {
                out["spid"] = json!(sp);
            }
            if s.done {
                out["stats"] = s.stats.clone().unwrap_or(Value::Null);
                out["cancelled"] = json!(s.cancelled);
                out["has_errors"] = json!(s.has_errors);
            }
            let empty = out["results"].as_array().is_none_or(|a| a.is_empty()) && messages.is_empty();
            (out, empty && !s.done)
        })
    }
}

fn msg_json(kind: &str, m: &ServerMsg, batch: u32, abs_line: i64) -> Value {
    json!({"kind": kind, "text": m.text, "number": m.number, "severity": m.severity, "state": m.state,
        "line": m.line, "abs_line": abs_line, "proc": m.proc, "server": m.server, "batch": batch})
}

fn local_msg(kind: &str, text: &str, number: i64, severity: u8, batch: u32) -> Value {
    json!({"kind": kind, "text": text, "number": number, "severity": severity, "state": 0,
        "line": 0, "abs_line": 0, "proc": "", "server": "", "batch": batch})
}

fn rows_text(n: u64) -> String {
    if n == 1 {
        "(1 linha afetada)".to_string()
    } else {
        format!("({n} linhas afetadas)")
    }
}

#[derive(Default)]
struct Ctx {
    batch_no: u32,
    start_line: usize,
    line_offset: usize,
    max_rows: usize,
    hidden: bool,
    cur: Option<usize>,
    in_result: bool,
    ack_seen: bool,
    stop: bool,
    lost: bool,
    rows_returned: u64,
    rows_affected: u64,
    result_sets: u64,
    transactions: u64,
    batches: u64,
    tokens: u64,
    /// Algum lote deste pedido ja chegou ao servidor (ele pode ter executado parte).
    any_sent: bool,
    /// A conexao estava ociosa ha tempo quando o pedido comecou.
    stale: bool,
    /// Erro 596 (sessao em estado KILL): o servidor recusou o lote sem executa-lo e fechou a conexao.
    killed: Option<Value>,
}

fn utf16_batch(txn: [u8; 8], text: &str) -> Vec<u8> {
    let mut p = encode_all_headers(txn, 1);
    p.reserve(text.len() * 2);
    for u in text.encode_utf16() {
        p.extend_from_slice(&u.to_le_bytes());
    }
    p
}

fn handle(job: &Job, sess: &mut Session, cols: &mut Vec<Column>, c: &mut Ctx, t: Tok) {
    match t {
        Tok::ColMeta(cs) => {
            *cols = cs;
            if cols.is_empty() {
                c.cur = None;
                return;
            }
            c.result_sets += 1;
            c.in_result = true;
            job.with(|s| {
                s.results.push(ResultSet { columns: cols.clone(), rows: Vec::new(), truncated: false, batch: c.batch_no });
                c.cur = Some(s.results.len() - 1);
            });
            job.notify.notify_waiters();
        }
        Tok::Row(r) => {
            c.rows_returned += 1;
            if let Some(i) = c.cur {
                let max = c.max_rows;
                let wake = job.with(|s| {
                    let rs = &mut s.results[i];
                    if rs.rows.len() < max {
                        rs.rows.push(r);
                        rs.rows.len() % 256 == 0
                    } else {
                        let first = !rs.truncated;
                        rs.truncated = true;
                        first
                    }
                });
                if wake {
                    job.notify.notify_waiters();
                }
            }
        }
        Tok::Info(m) => {
            if !c.hidden {
                job.push_msg(msg_json("info", &m, c.batch_no, 0));
            }
        }
        Tok::Error(m) => {
            let abs = if m.line > 0 && m.proc.is_empty() { (c.line_offset + c.start_line) as i64 + m.line as i64 - 1 } else { m.line as i64 };
            if m.number == 596 && m.severity >= 20 {
                c.killed = Some(msg_json("error", &m, c.batch_no, abs));
            } else {
                job.push_msg(msg_json("error", &m, c.batch_no, abs));
            }
        }
        Tok::Done { token, status, count, .. } => {
            if status & DONE_ATTN != 0 {
                c.ack_seen = true;
            }
            if status & DONE_COUNT != 0 && token != TOKEN_DONEPROC {
                if !c.in_result {
                    c.rows_affected += count;
                }
                if !c.hidden && !sess.nocount {
                    job.push_msg(json!({"kind": "rows", "text": rows_text(count), "number": count, "severity": 0, "state": 0,
                        "line": 0, "abs_line": 0, "proc": "", "server": "", "batch": c.batch_no}));
                }
            }
            c.in_result = false;
            c.cur = None;
        }
        Tok::Env(Env::Database(d)) => {
            sess.database = d.clone();
            job.with(|s| s.database = d);
        }
        Tok::Env(Env::BeginTran(d)) => {
            sess.in_txn = true;
            sess.txn_desc = d;
            c.transactions += 1;
            job.with(|s| s.in_txn = true);
        }
        Tok::Env(Env::CommitTran | Env::RollbackTran) => {
            sess.in_txn = false;
            sess.txn_desc = [0; 8];
            job.with(|s| s.in_txn = false);
        }
        _ => {}
    }
}

/// Le uma mensagem de resposta inteira (ate EOM). `Some(texto)` = a conexao caiu durante a leitura.
async fn read_message(sess: &mut Session, job: &Job, c: &mut Ctx) -> Option<String> {
    sess.reader.begin();
    let mut cols: Vec<Column> = Vec::new();
    loop {
        match sess.reader.next(&cols).await {
            Ok(Some(t)) => {
                c.tokens += 1;
                handle(job, sess, &mut cols, c, t);
            }
            Ok(None) => return None,
            Err(e) => return Some(e.downcast_ref::<IoLost>().map(|l| l.0.clone()).unwrap_or_else(|| format!("{LOST_MSG} ({e})"))),
        }
    }
}

/// A conexao caiu: marca como morta e informa o erro (com a perda da transacao aberta, se havia). A proxima
/// requisicao nesta conexao reabre sozinha. `held` = mensagem do servidor (596) no lugar do texto local.
fn fail(conn: &Conn, sess: &mut Session, job: &Job, c: &mut Ctx, text: &str, held: Option<Value>) {
    conn.dead.store(true, SeqCst);
    c.lost = true;
    c.stop = true;
    let mut t = text.to_string();
    if sess.in_txn {
        t.push_str(TXN_LOST);
        sess.in_txn = false;
        sess.txn_desc = [0; 8];
        job.with(|s| s.in_txn = false);
    }
    match held {
        Some(mut m) => {
            m["text"] = json!(t);
            job.push_msg(m);
        }
        None => job.push_msg(local_msg("error", &t, 0, 20, c.batch_no)),
    }
}

/// Conexao morta antes de o servidor receber o pedido: reabre com as mesmas credenciais (mesmo `conn`) e restaura o
/// banco. Com transacao aberta nao ha o que restabelecer (ela morreu junto): so informa o erro. `true` = voltou.
async fn revive(conn: &Conn, sess: &mut Session, job: &Job, c: &mut Ctx) -> bool {
    if sess.in_txn {
        fail(conn, sess, job, c, LOST_MSG, None);
        return false;
    }
    match tds::reconnect(conn, sess).await {
        Ok(r) => {
            job.with(|s| {
                s.spid = Some(r.spid);
                s.database = sess.database.clone();
                s.in_txn = false;
            });
            job.push_msg(local_msg("info", &format!("Conexão restabelecida com o servidor (spid {}).", r.spid), 0, 0, 0));
            if let Some(w) = r.db_warning {
                job.push_msg(local_msg("info", &format!("Não foi possível restaurar o banco de dados anterior: {w}"), 0, 0, 0));
            }
            true
        }
        Err(e) => {
            fail(conn, sess, job, c, &format!("{LOST_MSG} Não foi possível restabelecê-la: {e}"), None);
            false
        }
    }
}

enum Out {
    Done,
    /// O servidor nao chegou a executar o lote (socket ja fechado, escrita falhou, sessao em KILL).
    NotDelivered(String, Option<Value>),
    /// A conexao caiu com o lote em execucao: nao ha como saber o que foi feito.
    Lost(String),
}

async fn attempt(conn: &Conn, sess: &mut Session, job: &Job, c: &mut Ctx, text: &str, nocount0: bool) -> Out {
    sess.nocount = batches::nocount_after(text, nocount0);
    // sondagem logo antes de enviar: o servidor fecha conexoes ociosas sem avisar
    if sess.reader.is_closed().await {
        return Out::NotDelivered(LOST_MSG.into(), None);
    }
    let payload = utf16_batch(sess.txn_desc, text);
    if let Err(e) = conn.writer.lock().await.send(PacketType::SqlBatch as u8, &payload).await {
        return Out::NotDelivered(e.to_string(), None);
    }
    c.any_sent = true;
    let (tok0, b0, t0) = (c.tokens, conn.counters.b_recv.load(SeqCst), Instant::now());
    let failed = read_message(sess, job, c).await;
    if let Some(m) = c.killed.take() {
        let t = m["text"].as_str().unwrap_or(LOST_MSG).to_string();
        return Out::NotDelivered(t, Some(m));
    }
    match failed {
        None => Out::Done,
        // nenhum byte de resposta, logo apos o envio, numa conexao ociosa ha tempo: o socket ja estava fechado
        Some(t) if c.stale && c.tokens == tok0 && conn.counters.b_recv.load(SeqCst) == b0 && t0.elapsed() < Duration::from_millis(500) => Out::NotDelivered(t, None),
        Some(t) => Out::Lost(t),
    }
}

async fn run_batch(conn: &Conn, sess: &mut Session, job: &Job, c: &mut Ctx, text: &str) {
    c.batches += 1;
    {
        let _g = conn.gate.lock().await;
        if conn.cancel_req.load(SeqCst) {
            c.stop = true;
            return;
        }
        conn.sent.store(true, SeqCst);
    }
    // so o 1o lote do pedido, sem transacao aberta, pode ser reenviado (uma vez) numa conexao nova
    let first = !c.any_sent;
    let (mut retried, mut nocount0) = (false, sess.nocount);
    loop {
        match attempt(conn, sess, job, c, text, nocount0).await {
            Out::Done => break,
            Out::NotDelivered(_, _) if first && !retried && !sess.in_txn => {
                conn.dead.store(true, SeqCst);
                if !revive(conn, sess, job, c).await {
                    return;
                }
                retried = true;
                nocount0 = sess.nocount;
            }
            Out::NotDelivered(t, held) => {
                fail(conn, sess, job, c, &t, held);
                return;
            }
            Out::Lost(t) => {
                fail(conn, sess, job, c, &t, None);
                return;
            }
        }
    }
    {
        let _g = conn.gate.lock().await;
        conn.sent.store(false, SeqCst);
    }
    // ATTENTION enviado: a confirmacao (DONE_ATTN) pode vir depois do resultado completo.
    while !c.lost && conn.attn_sent.load(SeqCst) && !c.ack_seen {
        if let Some(t) = read_message(sess, job, c).await {
            fail(conn, sess, job, c, &t, None);
            return;
        }
    }
    if conn.cancel_req.load(SeqCst) {
        c.stop = true;
    }
}
async fn execute(conn: &Arc<Conn>, sess: &mut Session, sql: &str, opts: &Opts, job: &Job, c: &mut Ctx) {
    c.max_rows = opts.max_rows;
    c.line_offset = opts.line_offset;
    if let Some(db) = opts.db.as_deref().filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case(&sess.database)) {
        c.hidden = true;
        c.start_line = 1;
        run_batch(conn, sess, job, c, &format!("USE [{}]", db.replace(']', "]]"))).await;
        c.hidden = false;
        c.batches -= 1;
        if job.with(|s| s.has_errors) {
            return;
        }
    }
    for b in batches::split(sql) {
        for _ in 0..b.repeat {
            if c.stop {
                return;
            }
            c.batch_no += 1;
            c.start_line = b.start_line;
            run_batch(conn, sess, job, c, &b.text).await;
        }
    }
}

/// Executa `sql` na conexao e preenche `job`. Requisicoes na mesma conexao sao serializadas.
pub async fn run(conn: Arc<Conn>, sql: String, opts: Opts, job: Arc<Job>) {
    let sess = conn.session.lock().await;
    run_locked(&conn, sess, sql, opts, job).await;
}

/// Mantem a conexao viva: um `SELECT 1` descartado se ela esta ociosa ha mais de KEEPALIVE_AFTER, sem job em andamento
/// (serializado com os pedidos normais pela mesma trava da sessao). Conexao morta fica para o proximo pedido reabrir,
/// que informa o novo spid.
pub async fn keepalive(conn: Arc<Conn>) {
    let mut sess = conn.session.lock().await;
    if conn.dead.load(SeqCst) || conn.idle_for() < KEEPALIVE_AFTER {
        return;
    }
    if sess.reader.is_closed().await {
        conn.dead.store(true, SeqCst);
        return;
    }
    let job = Job::new(conn.id);
    let opts = Opts { max_rows: 1, ..Opts::default() };
    run_locked(&conn, sess, "SELECT 1".into(), opts, job).await;
}

async fn run_locked(conn: &Arc<Conn>, mut sess: tokio::sync::MutexGuard<'_, Session>, sql: String, opts: Opts, job: Arc<Job>) {
    let t0 = Instant::now();
    job.with(|s| {
        s.database = sess.database.clone();
        s.in_txn = sess.in_txn;
    });
    let mut c = Ctx { stale: conn.idle_for() >= Duration::from_secs(5), ..Ctx::default() };
    // o servidor fecha conexoes ociosas (casSQL: 600 s): detecta o FIN/RST antes de enviar e reabre sem o usuario notar
    if !conn.dead.load(SeqCst) && sess.reader.is_closed().await {
        conn.dead.store(true, SeqCst);
    }
    if conn.dead.load(SeqCst) {
        revive(conn, &mut sess, &job, &mut c).await;
    }
    let finished = Arc::new(AtomicBool::new(false));
    let snap0 = conn.counters.snap();
    let mut timer = None;
    if !c.lost {
        {
            let _g = conn.gate.lock().await;
            for f in [&conn.cancel_req, &conn.attn_sent, &conn.timed_out, &conn.sent] {
                f.store(false, SeqCst);
            }
            conn.active.store(true, SeqCst);
        }
        if opts.timeout_s > 0 {
            let (cn, fin, d) = (conn.clone(), finished.clone(), Duration::from_secs(opts.timeout_s));
            timer = Some(tokio::spawn(async move {
                tokio::time::sleep(d).await;
                let _g = cn.gate.lock().await;
                if !fin.load(SeqCst) {
                    cn.timed_out.store(true, SeqCst);
                    cn.cancel_req.store(true, SeqCst);
                    if cn.sent.load(SeqCst) {
                        let _ = cn.send_attention().await;
                    }
                }
            }));
        }
        execute(conn, &mut sess, &sql, &opts, &job, &mut c).await;
        {
            let _g = conn.gate.lock().await;
            finished.store(true, SeqCst);
            conn.active.store(false, SeqCst);
        }
        if let Some(t) = timer {
            t.abort();
        }
    }
    let timed_out = conn.timed_out.load(SeqCst);
    let cancelled = conn.cancel_req.load(SeqCst) && !timed_out && !c.lost;
    if timed_out && !c.lost {
        job.push_msg(local_msg("error", "Tempo limite de execução expirado.", -2, 11, c.batch_no));
    } else if cancelled {
        job.push_msg(local_msg("info", "Consulta cancelada pelo usuário.", 0, 0, c.batch_no));
    }
    let snap1 = conn.counters.snap();
    let elapsed = t0.elapsed().as_millis() as u64;
    let wait_ms = (snap1.wait_ns.saturating_sub(snap0.wait_ns) / 1_000_000).min(elapsed);
    let (db, txn) = (sess.database.clone(), sess.in_txn);
    job.with(|s| {
        s.done = true;
        s.cancelled = cancelled;
        s.elapsed_ms = elapsed;
        s.database = db;
        s.in_txn = txn;
        s.stats = Some(json!({
            "elapsed_ms": elapsed, "wait_ms": wait_ms, "client_ms": elapsed - wait_ms, "batches": c.batches,
            "roundtrips": c.batches, "packets_sent": snap1.pk_sent - snap0.pk_sent, "packets_received": snap1.pk_recv - snap0.pk_recv,
            "bytes_sent": snap1.b_sent - snap0.b_sent, "bytes_received": snap1.b_recv - snap0.b_recv,
            "result_sets": c.result_sets, "rows_returned": c.rows_returned, "rows_affected": c.rows_affected, "transactions": c.transactions,
        }));
    });
    conn.touch();
    *job.finished_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    job.notify.notify_waiters();
}
