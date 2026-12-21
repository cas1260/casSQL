//! `/api/plan`: busca no servidor os metadados das tabelas citadas e chama `plan::build`.
//! Os metadados vem de uma conexao temporaria (nao mexe na sessao do editor nem espera por consulta em andamento).

use crate::exec::{self, Job, Opts};
use crate::plan::{self, IndexMeta, TableMeta, TableRef};
use crate::tds::{self, Conn};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

fn qn(s: &str) -> String {
    format!("[{}]", s.replace(']', "]]"))
}
fn qs(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

/// Executa `f` numa thread com pilha grande (parser e planejador sao recursivos) e captura panics.
async fn big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
        })
        .map_err(|e| anyhow!("não foi possível iniciar o planejador: {e}"))?;
    rx.await.map_err(|_| anyhow!("falha interna no planejador"))?.map_err(|_| anyhow!("Erro interno ao montar o plano de execução."))
}

type Rows = Vec<Vec<Option<String>>>;

async fn rows(conn: &Arc<Conn>, sql: String) -> Result<Rows> {
    let job = Job::new(conn.id);
    exec::run(conn.clone(), sql, Opts { max_rows: 1_000_000, ..Opts::default() }, job.clone()).await;
    if let Some(e) = job.with_messages().into_iter().find(|m| m["kind"] == "error") {
        bail!("{}", e["text"].as_str().unwrap_or("erro ao consultar metadados"));
    }
    let s = job.st.lock().unwrap_or_else(|e| e.into_inner());
    Ok(s.results.first().map(|r| r.rows.clone()).unwrap_or_default())
}

fn filter(tabs: &[&TableRef], alias_s: &str, alias_o: &str) -> String {
    tabs.iter().map(|t| format!("({alias_s}.name = {} AND {alias_o}.name = {})", qs(&t.schema), qs(&t.table))).collect::<Vec<_>>().join(" OR ")
}

async fn fetch(conn: &Arc<Conn>, db: &str, tabs: &[&TableRef], default_db: &str, meta: &mut HashMap<String, TableMeta>) -> Result<()> {
    let d = qn(db);
    let w = filter(tabs, "s", "o");
    let key = |sc: &str, t: &str| TableRef { db: Some(db.to_string()), schema: sc.to_string(), table: t.to_string() }.key(default_db);

    let sql = format!(
        "SELECT s.name, o.name, ISNULL(SUM(CASE WHEN p.index_id IN (0,1) THEN p.rows ELSE 0 END), 0), \
         ISNULL(SUM(au.used_pages), 0) \
         FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
         LEFT JOIN {d}.sys.partitions p ON p.object_id = o.object_id \
         LEFT JOIN {d}.sys.allocation_units au ON au.container_id = p.partition_id \
         WHERE o.type IN ('U','V') AND ({w}) GROUP BY s.name, o.name"
    );
    for r in rows(conn, sql).await? {
        let (sc, t) = (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default());
        let m = meta.entry(key(&sc, &t)).or_default();
        m.rows = r[2].as_deref().unwrap_or("0").parse().unwrap_or(0);
        m.pages = r[3].as_deref().unwrap_or("0").parse().unwrap_or(0);
    }

    let sql = format!(
        "SELECT s.name, o.name, c.name FROM {d}.sys.columns c JOIN {d}.sys.objects o ON o.object_id = c.object_id \
         JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN ('U','V') AND ({w}) ORDER BY s.name, o.name, c.column_id"
    );
    for r in rows(conn, sql).await? {
        let (sc, t) = (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default());
        meta.entry(key(&sc, &t)).or_default().columns.push(r[2].clone().unwrap_or_default());
    }

    let sql = format!(
        "SELECT s.name, o.name, i.name, i.index_id, i.is_unique, i.is_primary_key, ic.key_ordinal, c.name \
         FROM {d}.sys.indexes i JOIN {d}.sys.objects o ON o.object_id = i.object_id JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
         LEFT JOIN {d}.sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.key_ordinal > 0 \
         LEFT JOIN {d}.sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE o.type IN ('U','V') AND i.index_id > 0 AND ({w}) ORDER BY s.name, o.name, i.index_id, ic.key_ordinal"
    );
    let mut cur: Option<(String, String, i64)> = None;
    for r in rows(conn, sql).await? {
        let (sc, t) = (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default());
        let (name, id) = (r[2].clone().unwrap_or_default(), r[3].as_deref().unwrap_or("0").parse::<i64>().unwrap_or(0));
        let flag = |i: usize| r[i].as_deref() == Some("1");
        let m = meta.entry(key(&sc, &t)).or_default();
        if cur.as_ref() != Some(&(sc.clone(), t.clone(), id)) {
            m.indexes.push(IndexMeta { name: name.clone(), clustered: id == 1, unique: flag(4), primary: flag(5), columns: Vec::new() });
            cur = Some((sc.clone(), t.clone(), id));
        }
        if let (Some(col), Some(ix)) = (r[7].clone(), m.indexes.last_mut()) {
            ix.columns.push(col);
        }
    }
    Ok(())
}

pub async fn plan(conn: &Arc<Conn>, sql: &str, db: Option<String>, actual_rows: Option<Vec<u64>>) -> Result<Value> {
    // banco corrente: o pedido, senao o da sessao (se nao estiver ocupada), senao o do logon
    let default_db = match db {
        Some(d) => d,
        None => match conn.session.try_lock() {
            Ok(s) => s.database.clone(),
            Err(_) if conn.creds.database.is_empty() => "master".into(),
            Err(_) => conn.creds.database.clone(),
        },
    };
    let text = sql.to_string();
    let refs = big_stack(move || plan::referenced_tables(&text)).await?;

    let mut meta: HashMap<String, TableMeta> = HashMap::new();
    if !refs.is_empty() {
        let mut creds = conn.creds.clone();
        creds.database = default_db.clone();
        let tmp = tds::open(&creds, 0).await.map_err(|e| anyhow!("Não foi possível ler os metadados para o plano: {e}"))?;
        let mut by_db: Vec<(String, Vec<&TableRef>)> = Vec::new();
        for t in &refs {
            let d = t.db.clone().unwrap_or_else(|| default_db.clone());
            match by_db.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&d)) {
                Some((_, v)) => v.push(t),
                None => by_db.push((d, vec![t])),
            }
        }
        for (d, tabs) in &by_db {
            fetch(&tmp, d, tabs, &default_db, &mut meta).await?;
        }
    }
    let (text, dd) = (sql.to_string(), default_db.clone());
    big_stack(move || plan::build(&text, &meta, &dd, actual_rows.as_deref())).await?
}
