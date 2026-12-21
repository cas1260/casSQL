mod attach;
pub mod eval;
pub mod procedural;
pub mod query;
pub mod sec; // SEC

use crate::eval::{
    apply_assign_op, data_type_to_string, eval_bool, eval_expr, eval_predicate, expr_to_sql,
    parse_sql_type_str, preprocess_sql, preprocess_sql_with_catalog, resolve_object_with_synonym,
    sql_value_eq_for_grouping, sql_value_group_key, ColumnBinding, RowContext,
};
use crate::query::{eval_from_and_where, execute_query_top, execute_query_with_outer, QueryExecOutcome};
use cassql_admin::AdminManager;
use cassql_agent::AgentManager;
use cassql_auth::AuthManager; // SEC: Permission/FromStr/AlterRoleAction/PermissionAction passaram para sec.rs
use cassql_backup::{
    backup_database, restore_filelistonly, restore_headeronly,
    restore_labelonly, BackupOptions, BackupType, RecoveryMode, RestoreOptions,
};
use cassql_catalog::{
    CatalogManager, ColumnMeta, ConstraintKind, ConstraintMeta, DatabaseState, FunctionKind,
    FunctionMeta, IndexCatalogMeta, IndexColumnMeta, ParamMeta, ProcedureMeta, RecoveryModel,
    ReferentialAction as CatRefAction, SequenceMeta, TableMeta, TriggerEvent as CatTriggerEvent,
    TriggerMeta, TriggerTiming as CatTriggerTiming, UserTypeMeta,
};
use cassql_core::{CasError, CasResult, IsolationLevel, TxnId};
use cassql_diag::{DiagnosticsRegistry, RequestInfo, SessionInfo};
use cassql_sql_lexer::{tokenize_spanned, Token};
use cassql_sql_parser::{
    parse_sql, AlterTableAction, Assignment, BackupKind,
    BackupOption, ColumnConstraint, ColumnDef as AstColumnDef, Cte, DataType as AstDataType, Expr, FunctionReturn,
    InsertSource, MergeClause, MergeMatchedAction, ObjectName, OrderByExpr, OutputClause,
    ProcParam, ReferentialAction as AstRefAction, RestoreKind, RestoreOption,
    SelectItem, SetExpr, Statement, TableConstraint, TableFactor, TableWithJoins, TopClause,
    TriggerEvent as AstTriggerEvent, TriggerTiming as AstTriggerTiming,
};
use cassql_storage::{IndexKind, IndexMeta as StorageIndexMeta, RowId};
use cassql_txn::{LockMode, LockResource, TxnManager, UndoEntry};
use cassql_types::{implicit_convert, Collation, SqlBool, SqlType, SqlValue};
use cassql_wal::{RecoveryEngine, WalManager, WalRecord, WalRecordType};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub type CteMap = HashMap<String, ResultSet>;

// ============================================================================
// PERF: indices de chaves em memoria para PK/UNIQUE/FK e cache de expressoes parseadas
// ============================================================================

/// PERF: conjunto de chaves (normalizadas pela collation) de uma tabela, valido enquanto `version` for igual a
/// `StorageManager::table_version`. Qualquer mutacao fora do caminho incremental invalida (reconstroi na proxima
/// consulta, O(tabela) uma vez). `unique` = no maximo um RowId por chave, suporta remover/trocar em UPDATE/DELETE.
/// ponytail: sem limite de memoria (uma entrada por tabela/colunas/collation usadas); LRU se isso pesar.
pub(crate) struct KeySet {
    version: u64,
    table: String,
    cols: Vec<usize>,
    collation: Collation,
    unique: bool,
    keys: HashMap<Vec<u8>, RowId>,
}

fn perf_key_bytes(vals: &[SqlValue], idxs: &[usize], collation: Collation) -> Vec<u8> {
    let t: Vec<SqlValue> = idxs
        .iter()
        .map(|&i| vals.get(i).cloned().unwrap_or(SqlValue::Null))
        .collect();
    sql_value_group_key(&t, collation)
}

fn perf_key_id(sk: &str, cols: &[usize], collation: Collation, unique: bool) -> String {
    format!("{}|{:?}|{:?}|{}", sk, cols, collation, unique)
}

/// PERF: consulta o conjunto de chaves (construindo-o do heap se ausente/defasado). `ignore` = RowId a ignorar
/// (UPDATE da propria linha). Devolve se existe OUTRA linha com a mesma chave.
fn perf_key_exists(
    engine: &Engine,
    sk: &str,
    cols: &[usize],
    collation: Collation,
    tuple: &[SqlValue],
    unique: bool,
    ignore: Option<RowId>,
) -> CasResult<bool> {
    // ponytail: ordem de locks: nunca segura `perf_keys` junto com o catalogo (os dois lados soltam um antes do outro).
    let id = perf_key_id(sk, cols, collation, unique);
    let ver = engine.catalog.lock().unwrap().storage_ref().table_version(sk);
    let k = sql_value_group_key(tuple, collation);
    {
        let cache = engine.perf_keys.lock().unwrap();
        if let Some(e) = cache.get(&id) {
            if e.version == ver {
                return Ok(e.keys.get(&k).is_some_and(|&r| Some(r) != ignore));
            }
        }
    }
    // construir (O(tabela), uma vez por mudanca externa) sem segurar `perf_keys`
    let (keys, version) = {
        let cat = engine.catalog.lock().unwrap();
        let mut keys: HashMap<Vec<u8>, RowId> = HashMap::new();
        cat.storage_ref().for_each_row(sk, |rid, raw| {
            let vals: Vec<SqlValue> = serde_json::from_slice(raw).unwrap_or_default();
            keys.entry(perf_key_bytes(&vals, cols, collation)).or_insert(rid);
            Ok(())
        })?;
        (keys, cat.storage_ref().table_version(sk))
    };
    let hit = keys.get(&k).is_some_and(|&r| Some(r) != ignore);
    let mut cache = engine.perf_keys.lock().unwrap();
    if cache.len() > 256 {
        cache.clear();
    }
    cache.insert(
        id,
        KeySet { version, table: sk.to_string(), cols: cols.to_vec(), collation, unique, keys },
    );
    Ok(hit)
}

/// PERF: apos INSERT proprio (versao `v_before` -> `v_after`): acrescenta a chave nos conjuntos em dia.
fn perf_keys_after_insert(engine: &Engine, sk: &str, v_before: u64, v_after: u64, vals: &[SqlValue], rid: RowId) {
    let mut cache = engine.perf_keys.lock().unwrap();
    for e in cache.values_mut() {
        if e.table == sk && e.version == v_before {
            e.keys.entry(perf_key_bytes(vals, &e.cols, e.collation)).or_insert(rid);
            e.version = v_after;
        }
    }
}

/// PERF: apos UPDATE proprio: so conjuntos `unique` seguem em dia (os demais podem ter chaves repetidas e
/// reconstroem na proxima consulta).
#[allow(clippy::too_many_arguments)]
fn perf_keys_after_update(
    engine: &Engine,
    sk: &str,
    v_before: u64,
    v_after: u64,
    old_vals: &[SqlValue],
    new_vals: &[SqlValue],
    old_rid: RowId,
    new_rid: RowId,
) {
    let mut cache = engine.perf_keys.lock().unwrap();
    for e in cache.values_mut() {
        if e.table == sk && e.version == v_before && e.unique {
            let ok = perf_key_bytes(old_vals, &e.cols, e.collation);
            if e.keys.get(&ok) == Some(&old_rid) {
                e.keys.remove(&ok);
            }
            e.keys.insert(perf_key_bytes(new_vals, &e.cols, e.collation), new_rid);
            e.version = v_after;
        }
    }
}

/// PERF: apos DELETE proprio (mesma regra do UPDATE).
fn perf_keys_after_delete(engine: &Engine, sk: &str, v_before: u64, v_after: u64, old_vals: &[SqlValue], rid: RowId) {
    let mut cache = engine.perf_keys.lock().unwrap();
    for e in cache.values_mut() {
        if e.table == sk && e.version == v_before && e.unique {
            let ok = perf_key_bytes(old_vals, &e.cols, e.collation);
            if e.keys.get(&ok) == Some(&rid) {
                e.keys.remove(&ok);
            }
            e.version = v_after;
        }
    }
}

/// PERF: expressao escalar ("SELECT <expr>") parseada uma vez (CHECK, DEFAULT, coluna computada).
fn parse_scalar_cached(engine: &Engine, expr_sql: &str) -> CasResult<Option<Arc<Expr>>> {
    if let Some(e) = engine.perf_exprs.lock().unwrap().get(expr_sql) {
        return Ok(Some(e.clone()));
    }
    let parsed = parse_sql(&format!("SELECT {}", preprocess_sql(expr_sql)))?;
    if let Some(Statement::Query(q)) = parsed.into_iter().next() {
        if let SetExpr::Select(sel) = q.body {
            if let Some(SelectItem::Expr { expr, .. }) = sel.projection.into_iter().next() {
                let a = Arc::new(expr);
                let mut m = engine.perf_exprs.lock().unwrap();
                if m.len() > 4096 {
                    m.clear();
                }
                m.insert(expr_sql.to_string(), a.clone());
                return Ok(Some(a));
            }
        }
    }
    Ok(None)
}

/// PERF: indice (dados da linha -> RowIds) de uma tabela, usado so na recuperacao de queda para evitar um
/// scan completo por registro do WAL (antes: O(registros x linhas)).
#[derive(Default)]
struct RecIdx {
    tables: HashMap<String, HashMap<Vec<u8>, Vec<RowId>>>,
    // (tabela, linha) -> (copias ja no disco ao ver o primeiro registro, registros de redo vistos).
    redo_seen: HashMap<(String, Vec<u8>), (usize, usize)>,
}

impl RecIdx {
    fn relocate(
        &mut self,
        cat: &mut CatalogManager,
        table: &str,
        from: RowId,
        to: RowId,
        image: &[u8],
    ) -> CasResult<()> {
        let Ok(pages) = cat.storage_ref().table_pages(table) else {
            return Ok(());
        };
        // As duas páginas podem ter sido persistidas independentemente.
        if let Some(raw) = cat.storage_ref().get_row(from)? {
            let vals: Vec<SqlValue> = serde_json::from_slice(&raw)?;
            cat.storage().maintain_indexes_on_delete(table, &vals, from)?;
            cat.storage().delete_row(table, from)?;
            self.remove(table, &raw, from);
        }
        let current = cat.storage_ref().get_row(to)?;
        if current.as_deref() != Some(image) || !pages.contains(&to.page_id) {
            if let Some(raw) = current {
                let vals: Vec<SqlValue> = serde_json::from_slice(&raw)?;
                cat.storage().maintain_indexes_on_delete(table, &vals, to)?;
                self.remove(table, &raw, to);
            }
            cat.storage().restore_wal_row(table, to, image)?;
            self.add(table, image, to);
        }
        let vals: Vec<SqlValue> = serde_json::from_slice(image)?;
        cat.storage().restore_wal_indexes(table, &vals, to)
    }

    /// Redo idempotente com linhas identicas: o n-esimo registro de redo de uma mesma linha so insere se havia
    /// menos de n copias no disco quando o redo comecou (antes: qualquer copia presente bastava e perdia duplicatas).
    fn redo_needs_insert(&mut self, cat: &CatalogManager, table: &str, data: &[u8]) -> bool {
        let on_disk = self.table(cat, table).get(data).map_or(0, |v| v.len());
        let e = self
            .redo_seen
            .entry((table.to_string(), data.to_vec()))
            .or_insert((on_disk, 0));
        e.1 += 1;
        e.1 > e.0
    }

    fn table<'a>(
        &'a mut self,
        cat: &CatalogManager,
        table: &str,
    ) -> &'a mut HashMap<Vec<u8>, Vec<RowId>> {
        if !self.tables.contains_key(table) {
            let mut m: HashMap<Vec<u8>, Vec<RowId>> = HashMap::new();
            if let Ok(rows) = cat.storage_ref().scan_rows_with_ids(table) {
                for (rid, raw) in rows {
                    m.entry(raw).or_default().push(rid);
                }
            }
            self.tables.insert(table.to_string(), m);
        }
        self.tables.get_mut(table).unwrap()
    }

    fn add(&mut self, table: &str, data: &[u8], rid: RowId) {
        if let Some(m) = self.tables.get_mut(table) {
            m.entry(data.to_vec()).or_default().push(rid);
        }
    }

    fn remove(&mut self, table: &str, data: &[u8], rid: RowId) {
        if let Some(v) = self.tables.get_mut(table).and_then(|m| m.get_mut(data)) {
            if let Some(p) = v.iter().rposition(|r| *r == rid) {
                v.remove(p);
            }
        }
    }

    fn invalidate(&mut self, table: &str) {
        self.tables.remove(table);
        self.redo_seen.retain(|(t, _), _| t != table);
    }
}

/// Typed column metadata returned in `ResultSet` and `ExecResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedColumn {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

/// A single tabular result set with full `SqlType` column metadata and typed `SqlValue` rows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ResultSet {
    pub columns: Vec<TypedColumn>,
    pub rows: Vec<Vec<SqlValue>>,
}

/// Complete execution result returned by `Engine::execute`, `Engine::execute_in_session`,
/// and `Engine::execute_rpc`. Preserves all legacy string fields (`columns`, `rows`, `message`,
/// `rows_affected`) alongside full typed multi-result-set fields for TDS / drivers.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub message: String,
    pub rows_affected: usize,
    pub result_sets: Vec<ResultSet>,
    pub typed_columns: Vec<TypedColumn>,
    pub typed_rows: Vec<Vec<SqlValue>>,
    pub info_messages: Vec<String>,
    pub return_status: Option<i32>,
    pub output_params: Vec<(String, SqlValue)>,
    pub db_changed_to: Option<String>,
    /// W4: ordem real dos eventos do lote (result sets, contagens de DML, erros não fatais).
    pub events: Vec<ExecEvent>,
}

/// Erro de statement (ou mensagem informativa 3621) entregue ao cliente sem abortar o lote.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecError {
    pub number: i32,
    pub state: u8,
    pub severity: u8,
    pub message: String,
    pub procedure: String,
    pub line: i32,
}

/// Evento ordenado de um lote: `ResultSet(i)` indexa `ExecResult::result_sets`.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecEvent {
    ResultSet(usize),
    Count(usize),
    Error(ExecError),
    /// RT: mensagem informativa (PRINT, RAISERROR sev<=10) na ordem do lote.
    Info(String),
}

/// RT: erro -> (numero, estado, severidade, mensagem) como o SQL Server reporta ao cliente.
pub fn classify_error(err: &CasError) -> (i32, u8, u8, String) {
    match err {
        // SEC: erros de seguranca (229/230/262/916/15xxx...) com estado/severidade do SQL Server.
        CasError::Sql { number, message } if cassql_auth::sec_error_class(*number).is_some() => {
            let (st, sv) = cassql_auth::sec_error_class(*number).unwrap_or((1, 16));
            (*number, st, sv, message.clone())
        }
        CasError::Sql { number, message } => {
            let state = match *number {
                515 => 2,
                547 => 0,
                2714 => 6,
                220 | 8115 => 2,
                1222 => 51,
                18456
                    if message.contains("RESTRICTED_USER")
                        || message.contains("Failed to open the explicitly specified database") =>
                {
                    38
                }
                18456 => 8,
                _ => 1,
            };
            let sev = match *number {
                102 | 103 | 105 | 111 | 113 | 128 | 153 | 156 | 170 | 174 | 191 | 195 | 319 | 10759 | 4103 | 1074 | 1046 => 15, // PAR: +113, +191
                18456 | 6102 | 2557 | 2571 => 14,
                8631 => 17, // PAR
                1222 => 16,
                _ => 16,
            };
            (*number, state, sev, message.clone())
        }
        CasError::Permission(msg) => (229, 5, 14, msg.clone()),
        CasError::NotFound(msg) => (208, 1, 16, msg.clone()),
        CasError::Invalid(msg) => {
            if let Some(rest) = msg.strip_prefix("table exists: ") {
                let name = rest.rsplit('.').next().unwrap_or(rest);
                (
                    2714,
                    6,
                    16,
                    format!("There is already an object named '{}' in the database.", name),
                )
            } else {
                (102, 1, 15, msg.clone())
            }
        }
        CasError::Protocol(msg) => (17832, 1, 20, msg.clone()),
        CasError::NotImplemented(msg) => (1000, 1, 16, msg.clone()),
        CasError::Storage(msg) => (824, 1, 16, msg.clone()),
        CasError::Serde(msg) => (50000, 1, 16, msg.clone()),
        CasError::Io(e) => (50000, 1, 16, e.to_string()),
    }
}

/// RT: erro com estado/severidade de RAISERROR/THROW e procedure de origem (consome `raised`/`err_proc`).
pub fn exec_error_from(session: &mut SessionState, err: &CasError) -> ExecError {
    let (number, mut state, mut severity, message) = classify_error(err);
    let mut procedure = session
        .proc_stack
        .last()
        .map(|p| p.1.clone())
        .unwrap_or_default();
    if let Some(p) = session.err_proc.take() {
        procedure = p;
    }
    if let Some(r) = session.raised.take() {
        if r.number == number && r.message == message {
            state = r.state;
            severity = r.severity;
        }
    }
    // PAR: erros de sintaxe/aninhamento trazem a linha (relativa ao lote) gravada pelo parser/lexer.
    let line = if matches!(number, 102 | 105 | 113 | 156 | 191 | 8631) {
        // PAR: linha vem de `session.err_line` (abaixo); se o erro nasceu nesta thread (EXEC dinâmico), o lexer a tem.
        cassql_sql_lexer::take_error_line().map(|l| l as i32).unwrap_or(1)
    } else {
        session.cur_line.max(1) // RT: linha real da instrucao (marcadores do parser)
    };
    let line = session.err_line.take().unwrap_or(line);
    ExecError {
        number,
        state,
        severity,
        message,
        procedure,
        line,
    }
}

/// RT: junta ao `out` o que um callee abortado deixou em `session.partial_out`.
pub(crate) fn absorb_partial(session: &mut SessionState, out: &mut ExecResult) {
    if let Some(p) = session.partial_out.take() {
        procedural::merge_exec_result(out, p);
    }
}

/// RT: erros de statement que NAO abortam o lote (SQL Server: statement-terminating).
pub(crate) fn statement_error_continues(session: &SessionState, err: &CasError) -> bool {
    // RT2: RAISERROR (numero >= 50000 sem THROW) nao honra XACT_ABORT: o lote continua.
    let raiserror = !session.batch_abort && matches!(err, CasError::Sql { number, .. } if *number >= 50000);
    if session.try_depth > 0
        || session.strict_depth > 0
        || (session.xact_abort && !raiserror)
        || session.batch_abort
    {
        return false;
    }
    match err {
        CasError::Sql { number, .. } => !matches!(
            *number,
            102 | 105 | 134 | 137 | 156 | 170 | 207 | 208 | 217 | 3609 | 1205
        ),
        CasError::NotFound(_) | CasError::Invalid(_) => false,
        CasError::Permission(_) => true,
        _ => false,
    }
}

/// RT: registra o erro de statement como evento do lote (+ 3621 quando o SQL Server o envia).
pub(crate) fn record_stmt_error(
    session: &mut SessionState,
    out: &mut ExecResult,
    err: &CasError,
    dml: bool,
) {
    let ee = exec_error_from(session, err);
    let err_line = ee.line;
    session.last_error = ee.number;
    // SQL Server acrescenta 3621 aos erros de execucao de INSERT/UPDATE/DELETE/MERGE (nao a SELECT/RAISERROR/THROW).
    let terminated = dml && ee.number != 3621 && !(50000..60000).contains(&ee.number)
        || matches!(ee.number, 515 | 547 | 2601 | 2627 | 2628 | 544 | 8101 | 3906);
    out.events.push(ExecEvent::Error(ee));
    if terminated {
        out.events.push(ExecEvent::Error(ExecError {
            number: 3621,
            state: 0,
            severity: 0,
            message: "The statement has been terminated.".into(),
            procedure: String::new(),
            line: err_line,
        }));
    }
}

/// RT: leitura READ COMMITTED sem bloqueio: esconde o que outras transacoes ativas inseriram/alteraram
/// e devolve o que apagaram (visao do ultimo estado confirmado). READ UNCOMMITTED le tudo.
/// ponytail: sem bloqueio de leitor (nao espera o escritor); versao simples via undo log das outras transacoes.
pub(crate) fn committed_scan(
    engine: &Engine,
    session: &SessionState,
    storage_key: &str,
) -> CasResult<Vec<Vec<u8>>> {
    let cat = engine.catalog.lock().unwrap();
    let rows = cat.storage_ref().scan_rows_with_ids(storage_key)?;
    if session.isolation_level == IsolationLevel::ReadUncommitted && cassql_core::det::current().is_none() {
        drop(cat);
        return Ok(rows.into_iter().map(|(_, r)| r).collect());
    }
    let others = engine.txn.lock().unwrap().other_active_undo(session.current_txn);
    drop(cat);
    if others.is_empty() {
        return Ok(rows.into_iter().map(|(_, r)| r).collect());
    }
    let mut rows: Vec<(RowId, Vec<u8>, bool)> = rows.into_iter().map(|(i, r)| (i, r, true)).collect();
    // Do mais novo para o mais antigo: o ultimo `old_row` aplicado e o estado confirmado.
    for entry in others.iter().rev() {
        match entry {
            UndoEntry::Insert { table, page_id, slot_id } if table == storage_key => {
                let rid = RowId::new(*page_id, *slot_id);
                if let Some(r) = rows.iter_mut().find(|(i, _, keep)| *i == rid && *keep) {
                    r.2 = false;
                }
            }
            UndoEntry::Update { table, page_id, slot_id, old_row } if table == storage_key => {
                let rid = RowId::new(*page_id, *slot_id);
                if let Some(r) = rows.iter_mut().find(|(i, _, keep)| *i == rid && *keep) {
                    r.1 = old_row.clone();
                }
            }
            UndoEntry::Delete { table, page_id, slot_id, old_row } if table == storage_key => {
                rows.push((RowId::new(*page_id, *slot_id), old_row.clone(), true));
            }
            _ => {}
        }
    }
    // O Raft usa a mesma ordem física após reconstruir linhas apagadas.
    if cassql_core::det::current().is_some() {
        rows.sort_by_key(|(id, _, _)| (id.page_id, id.slot_id));
    }
    Ok(rows.into_iter().filter(|(_, _, k)| *k).map(|(_, r, _)| r).collect())
}

/// RT: nome duplicado em DECLARE dentro do mesmo lote (varre blocos/IF/WHILE/TRY).
fn find_dup_declare(stmts: &[Statement], seen: &mut HashSet<String>) -> Option<String> {
    for st in stmts {
        match st {
            Statement::Declare { items } => {
                for it in items {
                    let name = match it {
                        cassql_sql_parser::DeclareItem::Var { name, .. }
                        | cassql_sql_parser::DeclareItem::TableVar { name, .. } => name,
                    };
                    if !seen.insert(name.to_ascii_lowercase()) {
                        return Some(name.clone());
                    }
                }
            }
            Statement::Block(b) => {
                if let Some(d) = find_dup_declare(b, seen) {
                    return Some(d);
                }
            }
            Statement::If { then_branch, else_branch, .. } => {
                if let Some(d) = find_dup_declare(std::slice::from_ref(then_branch.as_ref()), seen) {
                    return Some(d);
                }
                if let Some(e) = else_branch {
                    if let Some(d) = find_dup_declare(std::slice::from_ref(e.as_ref()), seen) {
                        return Some(d);
                    }
                }
            }
            Statement::While { body, .. } => {
                if let Some(d) = find_dup_declare(std::slice::from_ref(body.as_ref()), seen) {
                    return Some(d);
                }
            }
            Statement::TryCatch { try_body, catch_body } => {
                if let Some(d) = find_dup_declare(try_body, seen) {
                    return Some(d);
                }
                if let Some(d) = find_dup_declare(catch_body, seen) {
                    return Some(d);
                }
            }
            _ => {}
        }
    }
    None
}

/// RT: usado pelo servidor quando o lote termina em erro: devolve o que o lote produziu
/// antes do erro (result sets, contagens, mensagens) seguido dos eventos de erro.
pub fn finalize_error(session: &mut SessionState, err: &CasError) -> ExecResult {
    let mut out = session.partial_out.take().unwrap_or_default();
    record_stmt_error(session, &mut out, err, false);
    out
}

impl ExecResult {
    /// RT: mensagem informativa em ordem (PRINT / RAISERROR sev<=10).
    pub fn push_info(&mut self, msg: String) {
        self.info_messages.push(msg.clone());
        self.events.push(ExecEvent::Info(msg.clone()));
        self.message = msg;
    }

    /// Registra a contagem "(n rows affected)" de um DML (inclusive 0), respeitando SET NOCOUNT.
    pub fn push_count(&mut self, session: &SessionState, n: usize) {
        if !session.nocount {
            self.events.push(ExecEvent::Count(n));
        }
    }

    pub fn push_result_set(&mut self, rs: ResultSet) {
        self.events.push(ExecEvent::ResultSet(self.result_sets.len()));
        self.columns = rs.columns.iter().map(|c| c.name.clone()).collect();
        self.rows = rs
            .rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_string_repr()).collect())
            .collect();
        self.typed_columns = rs.columns.clone();
        self.typed_rows = rs.rows.clone();
        self.message = format!("{} row(s) returned.", rs.rows.len());
        self.result_sets.push(rs);
    }
}

/// Active error info exposed inside a `BEGIN CATCH ... END CATCH` block.
#[derive(Debug, Clone)]
pub struct CatchErrorInfo {
    pub number: i32,
    pub message: String,
    pub severity: u8,
    pub state: u8,
    pub procedure: Option<String>,
    pub line: i32,
}

/// Prepared statement stored per-session for `sp_prepare` / `sp_execute` / `sp_prepexec`.
#[derive(Debug, Clone)]
pub struct PreparedStmt {
    pub handle: i32,
    pub params_decl: String,
    pub sql: String,
}

/// Per-connection / per-session execution state enabling concurrent multi-session TDS execution.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub session_id: u16,
    /// Identidade SQL autenticada no LOGIN7 de uma conexão Raft.
    pub cluster_principal_id: Option<i32>,
    pub current_db: String,
    pub login_name: String,
    pub host_name: String,
    pub app_name: String,
    pub isolation_level: IsolationLevel,
    pub current_txn: Option<TxnId>,
    /// Índice confirmado do BEGIN Raft, usado como descritor da conexão TDS.
    pub cluster_txn_index: Option<u64>,
    pub trancount: usize,
    pub xact_abort: bool,
    pub nocount: bool,
    pub implicit_transactions: bool,
    pub identity_insert_table: Option<String>,
    pub variables: HashMap<String, SqlValue>,
    pub temp_tables: HashMap<String, (TableMeta, Vec<Vec<SqlValue>>)>,
    /// procedures `#p` da sessão (no SQL Server só a sessão que cria as vê; somem no fim da conexão). Antes iam para o catálogo e
    /// outras sessões as viam e executavam (NEO3A r17).
    pub temp_procs: HashMap<String, ProcedureMeta>,
    pub last_rowcount: i64,
    pub last_error: i32,
    pub scope_identity: Option<SqlValue>,
    pub last_identity: Option<SqlValue>,
    pub user_name: String,
    pub collation: Collation,
    pub catch_error: Option<CatchErrorInfo>,
    pub prepared_stmts: HashMap<i32, PreparedStmt>,
    pub next_prepared_handle: i32,
    pub proc_depth: usize,
    pub trigger_depth: usize,
    /// W4: >0 dentro de TRY (ou UDF): erro de statement propaga em vez de seguir o lote.
    pub try_depth: usize,
    /// W4: >0 dentro de UDF/trigger: qualquer erro propaga (comportamento "estrito").
    pub strict_depth: usize,
    /// W4: último erro foi THROW (aborta o lote mesmo fora de TRY).
    pub batch_abort: bool,
    /// W4: SET DATEFORMAT corrente (mdy/dmy/ymd/...); vazio = mdy.
    pub date_format: String,
    /// W4: SET DATEFIRST corrente (1..7).
    pub date_first: u8,
    /// W4: SET LOCK_TIMEOUT em ms (-1 = infinito).
    pub lock_timeout: i64,
    /// W4: eventos já produzidos quando um erro aborta o lote (o servidor os envia antes do erro).
    pub partial_out: Option<ExecResult>,
    /// W4: severidade/estado/procedure do último RAISERROR/THROW/erro (para o ERROR token e ERROR_*()).
    pub raised: Option<CatchErrorInfo>,
    /// W4: pilha de procedures em execução `(object_id, nome)`; base de @@PROCID/ERROR_PROCEDURE.
    pub proc_stack: Vec<(i32, String)>,
    /// W4: procedure mais interna onde o erro nasceu.
    pub err_proc: Option<String>,
    /// W4: SET ROWCOUNT n (0 = sem limite).
    pub row_limit: usize,
    /// SET TEXTSIZE n (padrao 2147483647; 0 -> 4096; -1 -> 2147483647).
    pub textsize: i32,
    /// W4: colunas atribuídas no UPDATE corrente (para `IF UPDATE(col)` em trigger); None = todas.
    pub trigger_cols: Option<HashSet<String>>,
    /// RT: linha (1-based) da instrução em execução; relativa ao lote, ou ao CREATE PROC dentro de procedure.
    pub cur_line: i32,
    /// RT: linha onde o erro nasceu quando ele cruzou uma procedure (consumida por `exec_error_from`).
    pub err_line: Option<i32>,
    /// Servidor com `--no-auth`: a sessão não passa pela autorização.
    pub auth_disabled: bool,
    /// Método de autenticação do logon (`SQL`, `NTLM`, `KERBEROS`), para `sys.dm_exec_connections`/`CONNECTIONPROPERTY`.
    pub auth_scheme: String,
}

impl SessionState {
    pub fn new(session_id: u16) -> Self {
        Self {
            session_id,
            cluster_principal_id: None,
            current_db: "master".to_string(),
            login_name: "sa".to_string(),
            host_name: "localhost".to_string(),
            app_name: "casSQL".to_string(),
            isolation_level: IsolationLevel::ReadCommitted,
            current_txn: None,
            cluster_txn_index: None,
            trancount: 0,
            xact_abort: false,
            nocount: false,
            implicit_transactions: false,
            identity_insert_table: None,
            variables: HashMap::new(),
            temp_tables: HashMap::new(),
            temp_procs: HashMap::new(),
            last_rowcount: 0,
            last_error: 0,
            scope_identity: None,
            last_identity: None,
            user_name: "dbo".to_string(),
            collation: Collation::default(),
            catch_error: None,
            prepared_stmts: HashMap::new(),
            next_prepared_handle: 1,
            proc_depth: 0,
            trigger_depth: 0,
            try_depth: 0,
            strict_depth: 0,
            batch_abort: false,
            date_format: String::new(),
            date_first: 7,
            lock_timeout: -1,
            partial_out: None,
            raised: None,
            proc_stack: Vec::new(),
            err_proc: None,
            row_limit: 0,
            textsize: 2_147_483_647,
            trigger_cols: None,
            cur_line: 1,
            err_line: None,
            auth_disabled: false,
            auth_scheme: "SQL".to_string(),
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new(51)
    }
}

/// RT2: opcoes SET de escopo de modulo (proc/trigger/funcao/sp_executesql/EXEC('..')): salvas na entrada
/// e restauradas na saida, para nao vazar ao chamador.
pub(crate) struct SetScope {
    nocount: bool,
    xact_abort: bool,
    implicit_transactions: bool,
    date_format: String,
    date_first: u8,
    lock_timeout: i64,
    row_limit: usize,
    textsize: i32,
    isolation_level: IsolationLevel,
    set_vars: Vec<(String, SqlValue)>,
}

impl SessionState {
    pub(crate) fn set_scope_save(&self) -> SetScope {
        SetScope {
            nocount: self.nocount,
            xact_abort: self.xact_abort,
            implicit_transactions: self.implicit_transactions,
            date_format: self.date_format.clone(),
            date_first: self.date_first,
            lock_timeout: self.lock_timeout,
            row_limit: self.row_limit,
            textsize: self.textsize,
            isolation_level: self.isolation_level,
            set_vars: self
                .variables
                .iter()
                .filter(|(k, _)| k.starts_with("set:"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// RT2: fecha o escopo. Erro com XACT_ABORT ligado dentro do modulo ainda aborta o lote e desfaz a transacao
    /// (SQL Server), mesmo que o chamador nao tenha XACT_ABORT.
    pub(crate) fn set_scope_end(&mut self, engine: &Engine, s: SetScope, failed: bool) {
        if failed && self.xact_abort && !s.xact_abort && self.try_depth == 0 {
            self.batch_abort = true;
            if let Some(tid) = self.current_txn.take() {
                let _ = rollback_full_txn(engine, tid);
                self.trancount = 0;
            }
        }
        self.set_scope_restore(engine, s);
    }

    fn set_scope_restore(&mut self, engine: &Engine, s: SetScope) {
        if let Some(tid) = self.current_txn {
            let txn = engine.txn.lock().unwrap();
            if self.xact_abort != s.xact_abort {
                let _ = txn.set_xact_abort(tid, s.xact_abort);
            }
            if self.isolation_level != s.isolation_level {
                let _ = txn.set_isolation_level(tid, s.isolation_level);
            }
        }
        self.nocount = s.nocount;
        self.xact_abort = s.xact_abort;
        self.implicit_transactions = s.implicit_transactions;
        self.date_format = s.date_format;
        self.date_first = s.date_first;
        self.lock_timeout = s.lock_timeout;
        self.row_limit = s.row_limit;
        self.textsize = s.textsize;
        self.isolation_level = s.isolation_level;
        cassql_types::datetime::set_session_dateformat(&self.date_format);
        self.variables.retain(|k, _| !k.starts_with("set:"));
        for (k, v) in s.set_vars {
            self.variables.insert(k, v);
        }
    }
}

/// Shared, thread-safe casSQL database engine coordinating catalog, storage, WAL recovery,
/// ACID transactions/locking, auth, admin, SQL Agent, and live diagnostics.
pub struct Engine {
    pub data_dir: PathBuf,
    pub catalog: Arc<Mutex<CatalogManager>>,
    pub txn: Arc<Mutex<TxnManager>>,
    pub wal: Arc<Mutex<WalManager>>,
    pub auth: Arc<AuthManager>,
    pub admin: Arc<Mutex<AdminManager>>,
    pub agent: Arc<Mutex<AgentManager>>,
    pub diag: DiagnosticsRegistry,
    pub current_db: String,
    pub current_txn: Option<TxnId>,
    default_session: Mutex<SessionState>,
    next_spid: AtomicU16,
    /// spids das sessões vivas: `new_session` nunca entrega um deles (com o contador de 16 bits dando a volta, a conexão nova
    /// recebia o spid de uma sessão viva e herdava dela EXECUTE AS, cursores e cancelamento).
    live_spids: Mutex<HashSet<u16>>,
    next_request_id: AtomicU64,
    total_connections: AtomicU64,
    /// CAT2: transaction id -> session id (sys.dm_tran_locks.request_session_id). Pruned on read.
    pub txn_spid: Mutex<HashMap<u64, i32>>,
    // PERF: conjuntos de chaves PK/UNIQUE/FK e expressoes parseadas (ver KeySet / parse_scalar_cached).
    pub(crate) perf_keys: Mutex<HashMap<String, KeySet>>,
    pub(crate) perf_exprs: Mutex<HashMap<String, Arc<Expr>>>,
}

/// Faixa dos spids de sessão de usuário (51 é a sessão padrão do motor; acima de 32767 o `@@SPID` smallint saía negativo).
const SPID_FIRST: u16 = 52;
const SPID_LAST: u16 = 32767;

impl Engine {
    pub(crate) fn process_affinity_manual(&self) -> bool {
        self.admin.lock().unwrap().process_affinity_manual()
    }

    /// Opens the database engine at `data_dir`, initializing all subsystems and running
    /// ARIES-style WAL Crash Recovery (redo committed + undo uncommitted) before accepting queries.
    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        Self::open_with_buffer_pool(data_dir, 256)
    }

    /// Opens the database engine at `data_dir` with a custom buffer pool capacity (in 8KB pages),
    /// initializing all subsystems and running ARIES-style WAL Crash Recovery before accepting queries.
    pub fn open_with_buffer_pool(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        Self::open_engine(data_dir, buffer_pool_pages, true)
    }

    /// Abre um checkpoint Raft já validado pelo chamador, sem replay nem truncamento do WAL.
    pub fn open_verified_raft_checkpoint(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        for name in ["catalog_meta.json", "casdata.db", "caswal.log", "security.json"] {
            if !data_dir.join(name).symlink_metadata()?.is_file() {
                return Err(CasError::Storage("Arquivo obrigatório do checkpoint Raft inválido".into()));
            }
        }
        if data_dir.join(cassql_catalog::PENDING_RESTORE).try_exists()? || data_dir.join("indexes.dirty").try_exists()? {
            return Err(CasError::Storage("Checkpoint Raft exige recuperação local".into()));
        }
        Self::open_engine(data_dir, buffer_pool_pages, false)
    }

    fn open_engine(data_dir: PathBuf, buffer_pool_pages: usize, recover_wal: bool) -> CasResult<Self> {
        let catalog = Arc::new(Mutex::new(CatalogManager::open_with_buffer_pool(
            data_dir.clone(),
            buffer_pool_pages,
        )?));
        let mut wal = WalManager::open(data_dir.join("caswal.log"))?;
        if recover_wal {
            Self::recover_local_wal(&catalog, &mut wal)?;
        }

        // PERF: protocolo WAL: antes de uma pagina suja ir ao arquivo de dados (eviccao/flush), o buffer do log vai
        // ao SO; assim o undo de uma transacao nao confirmada existe mesmo se o processo morrer em seguida.
        let wal = Arc::new(Mutex::new(wal));
        {
            let w = wal.clone();
            let mut cat = catalog.lock().unwrap();
            // ponytail: ordem de locks catalogo -> wal (nenhum caminho segura o wal e pede o catalogo). `flush()` so
            // paga fsync se houver bytes novos; no commit o log ja foi sincronizado, entao e barato.
            cat.storage().set_pre_write_hook(Arc::new(move || {
                if let Ok(mut g) = w.lock() {
                    let _ = g.flush();
                }
            }));
        }

        let txn = TxnManager::new();
        let auth = AuthManager::open(&data_dir)?;
        let admin = AdminManager::open(data_dir.clone())?;
        let agent = if recover_wal {
            AgentManager::open(data_dir.clone())?
        } else {
            AgentManager::open_for_raft(data_dir.clone())?
        };
        let diag = DiagnosticsRegistry::new();

        let default_sess = SessionState::new(51);
        let now = Utc::now();
        diag.register_session(SessionInfo {
            session_id: default_sess.session_id as i32,
            login_name: default_sess.login_name.clone(),
            host_name: default_sess.host_name.clone(),
            program_name: default_sess.app_name.clone(),
            database_name: default_sess.current_db.clone(),
            status: "sleeping".to_string(),
            login_time: now,
            last_request_start: now,
            reads: 0,
            writes: 0,
            cpu_time_ms: 0,
            client_addr: "local".to_string(),
        });

        Ok(Self {
            data_dir,
            catalog,
            txn: Arc::new(Mutex::new(txn)),
            wal,
            auth: Arc::new(auth),
            admin: Arc::new(Mutex::new(admin)),
            agent: Arc::new(Mutex::new(agent)),
            diag,
            current_db: "master".to_string(),
            current_txn: None,
            default_session: Mutex::new(default_sess),
            next_spid: AtomicU16::new(SPID_FIRST),
            live_spids: Mutex::new(HashSet::new()),
            next_request_id: AtomicU64::new(1),
            total_connections: AtomicU64::new(1),
            txn_spid: Mutex::new(HashMap::new()),
            perf_keys: Mutex::new(HashMap::new()),
            perf_exprs: Mutex::new(HashMap::new()),
        })
    }

    fn recover_local_wal(catalog: &Mutex<CatalogManager>, wal: &mut WalManager) -> CasResult<()> {
        wal.repair_tail()?;
        // PERF: indice linha->RowId por tabela, mantido durante a recuperacao (antes: scan da tabela por registro).
        let rec_idx = std::cell::RefCell::new(RecIdx::default());
        let report = RecoveryEngine::recover_from_wal(
            wal,
            |rec| apply_wal_redo(&mut catalog.lock().unwrap(), rec, &mut rec_idx.borrow_mut()),
            |rec| apply_wal_undo(&mut catalog.lock().unwrap(), rec, &mut rec_idx.borrow_mut()),
        )?;
        // O WAL já aplicado é descartado depois de persistir o checkpoint.
        {
            let mut cat = catalog.lock().unwrap();
            cat.flush_pending()?;
            cat.storage().checkpoint()?;
        }
        if report.redo_applied > 0 || report.undo_applied > 0 {
            tracing::info!(
                "WAL crash recovery completed: redo={}, undo={}, scanned={}",
                report.redo_applied,
                report.undo_applied,
                report.records_scanned
            );
        }
        if report.records_scanned > 0 {
            wal.truncate()?;
            wal.append(0, WalRecordType::Checkpoint)?;
            wal.flush()?;
        }
        Ok(())
    }

    /// Cumulative connection / session count since engine startup (used by `@@CONNECTIONS`).
    pub fn connection_count(&self) -> u64 {
        self.total_connections
            .load(Ordering::Relaxed)
            .max(self.diag.list_connections().len() as u64)
            .max(self.diag.list_sessions().len() as u64)
    }

    /// Allocates a new SPID and registers a fresh `SessionState` in live diagnostics.
    /// O spid vai de 52 a 32767 (`KILL` aceita até 32767 e `@@SPID` é smallint), em rodízio, pulando os das sessões vivas.
    pub fn new_session(&self) -> SessionState {
        let spid = {
            let mut live = self.live_spids.lock().unwrap_or_else(|e| e.into_inner());
            let span = SPID_LAST - SPID_FIRST + 1;
            let start = self.next_spid.load(Ordering::Relaxed) - SPID_FIRST;
            // ponytail: só falha com 32716 sessões vivas ao mesmo tempo (o padrão de max_connections é 100); dar o erro 17809
            // exige `new_session` devolver `CasResult` nos 60 chamadores.
            let spid = (0..span)
                .map(|i| SPID_FIRST + (start + i) % span)
                .find(|s| !live.contains(s))
                .expect("todos os spids de 52 a 32767 estão em uso");
            live.insert(spid);
            self.next_spid.store(if spid == SPID_LAST { SPID_FIRST } else { spid + 1 }, Ordering::Relaxed);
            spid
        };
        self.total_connections.fetch_add(1, Ordering::Relaxed);
        let sess = SessionState::new(spid);
        let now = Utc::now();
        self.diag.register_session(SessionInfo {
            session_id: spid as i32,
            login_name: sess.login_name.clone(),
            host_name: sess.host_name.clone(),
            program_name: sess.app_name.clone(),
            database_name: sess.current_db.clone(),
            status: "sleeping".to_string(),
            login_time: now,
            last_request_start: now,
            reads: 0,
            writes: 0,
            cpu_time_ms: 0,
            client_addr: "local".to_string(),
        });
        sess
    }

    /// Rolls back any open transaction on `session` and unregisters it from live diagnostics.
    pub fn close_session(&self, session: &mut SessionState) {
        if let Some(tid) = session.current_txn.take() {
            let _ = rollback_full_txn(self, tid);
            session.trancount = 0;
        }
        self.auth.end_session(session.session_id); // SEC
        sec::end_session(session.session_id); // SEC: fecha chaves simetricas abertas
        procedural::drop_session_cursors(session.session_id);
        cassql_types::cancel::clear(session.session_id);
        self.diag.unregister_session(session.session_id as i32);
        // por último: o spid só volta a ser entregue depois de todo o estado dele ter sido limpo
        self.live_spids.lock().unwrap_or_else(|e| e.into_inner()).remove(&session.session_id);
    }

    /// Backward-compatible single-session SQL batch execution using the engine's default session.
    pub fn execute(&mut self, sql: &str) -> CasResult<ExecResult> {
        let mut sess = self.default_session.lock().unwrap().clone();
        sess.current_db = self.current_db.clone();
        sess.current_txn = self.current_txn;
        let res = self.execute_in_session(&mut sess, sql);
        self.current_db = sess.current_db.clone();
        self.current_txn = sess.current_txn;
        *self.default_session.lock().unwrap() = sess;
        res
    }

    /// RT: como `execute_in_session`, mas qualquer erro de statement falha a chamada (uso interno:
    /// USE do login, TransactionManager, reset de pool).
    pub fn execute_in_session_strict(
        &self,
        session: &mut SessionState,
        sql: &str,
    ) -> CasResult<ExecResult> {
        session.strict_depth += 1;
        let r = self.execute_in_session(session, sql);
        session.strict_depth -= 1;
        r
    }

    /// Thread-safe T-SQL batch execution inside a caller-owned `SessionState`.
    /// Multiple concurrent TDS sessions can call this simultaneously through `&Engine` / `Arc<Engine>`.
    pub fn execute_in_session(
        &self,
        session: &mut SessionState,
        sql: &str,
    ) -> CasResult<ExecResult> {
        self.wal.lock().unwrap().ensure_ready()?;
        let started = Instant::now();
        session.partial_out = None;
        cassql_types::datetime::set_session_dateformat(&session.date_format); // RT:
        if session.proc_depth == 0 && session.try_depth == 0 {
            session.batch_abort = false;
            session.err_line = None;
            session.err_proc = None;
            session.cur_line = 1;
        }
        let req_id = self.next_request_id.fetch_add(1, Ordering::SeqCst);
        let cmd = sql
            .split_whitespace()
            .next()
            .unwrap_or("BATCH")
            .to_ascii_uppercase();
        self.diag.register_request(RequestInfo {
            session_id: session.session_id as i32,
            request_id: req_id,
            command: cmd,
            sql_text: sql.to_string(),
            status: "running".to_string(),
            start_time: Utc::now(),
            wait_type: None,
            blocking_session_id: None,
            database_name: session.current_db.clone(),
        });

        let exec_res = self.execute_batches_inner(session, sql);
        // AGT: SQL Agent job steps (sessions named "casSQL Agent") must see a statement error as a failed step,
        // but the engine reports it as ExecEvent::Error inside Ok (batch not aborted).
        let exec_res = match exec_res {
            Ok(out) if session.app_name == "casSQL Agent" => {
                match out.events.iter().find_map(|e| match e {
                    ExecEvent::Error(x) if x.number != 3621 => Some((x.number, x.message.clone())),
                    _ => None,
                }) {
                    Some((number, message)) => Err(CasError::Sql { number, message }),
                    None => Ok(out),
                }
            }
            other => other,
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.diag.unregister_request(session.session_id as i32, req_id);

        self.wal.lock().unwrap().ensure_ready()?;
        match exec_res {
            Ok(out) => {
                session.last_error = out
                    .events
                    .iter()
                    .rev()
                    .find_map(|e| match e {
                        ExecEvent::Error(x) if x.number != 3621 => Some(x.number),
                        _ => None,
                    })
                    .unwrap_or(0);
                let row_cnt = out
                    .result_sets
                    .iter()
                    .map(|rs| rs.rows.len() as u64)
                    .sum::<u64>()
                    .max(out.rows_affected as u64);
                self.diag.record_query_stat(sql, elapsed_us, row_cnt, true);
                Ok(out)
            }
            Err(err) => {
                let err_num = classify_error(&err).0;
                session.last_error = err_num;
                // Under SET XACT_ABORT ON, automatically rollback active explicit transaction on runtime error
                let raiserror = !session.batch_abort
                    && matches!(&err, CasError::Sql { number, .. } if *number >= 50000); // RT2
                if session.xact_abort && !raiserror {
                    if let Some(tid) = session.current_txn.take() {
                        let _ = rollback_full_txn(self, tid);
                        session.trancount = 0;
                    }
                }
                self.diag.record_query_stat(sql, elapsed_us, 0, false);
                Err(err)
            }
        }
    }

    fn execute_batches_inner(
        &self,
        session: &mut SessionState,
        sql: &str,
    ) -> CasResult<ExecResult> {
        let preprocessed = preprocess_sql_with_catalog(self, session, sql);
        // RT: parse com marcadores de linha (ERROR_LINE()/LineNumber reais).
        cassql_sql_lexer::reset_error_line(); // PAR
        let batches = match cassql_sql_parser::parse_batches_lined(&preprocessed) {
            Ok(b) => b,
            Err(e) => {
                // PAR: a linha do erro de sintaxe é por thread; o servidor formata o erro em outra thread,
                // então ela viaja na sessão (`err_line`, consumida em `exec_error_from`).
                if let Some(l) = cassql_sql_lexer::take_error_line() {
                    session.err_line = Some(l as i32);
                }
                return Err(e);
            }
        };
        let raw_batches = cassql_sql_lexer::split_batches(sql);
        let mut out = ExecResult::default();

        for (b_idx, stmts) in batches.into_iter().enumerate() {
            // RT: erro de compilacao 134 (DECLARE duplicado) falha o lote inteiro antes de executar.
            let mut seen = HashSet::new();
            if let Some(dup) = find_dup_declare(&stmts, &mut seen) {
                return Err(CasError::Sql {
                    number: 134,
                    message: format!("The variable name '{}' has already been declared. Variable names must be unique within a query batch or stored procedure.", dup),
                });
            }
            let raw_batch = raw_batches.get(b_idx).map(|s| s.as_str()).unwrap_or(sql);
            if let Err(e) = procedural::exec_statements(self, session, &stmts, Some(raw_batch), &mut out) {
                // RT: o que o lote ja produziu antes do erro segue para o cliente (ou para o chamador aninhado).
                absorb_partial(session, &mut out);
                session.partial_out = Some(out);
                return Err(e);
            }
        }

        Ok(out)
    }

    /// Thread-safe TDS RPC entry point supporting `sp_executesql`, `sp_prepare`/`sp_execute`/
    /// `sp_prepexec`/`sp_unprepare`, all system stored procedures, and user stored procedures.
    pub fn execute_rpc(
        &self,
        session: &mut SessionState,
        proc_name: &str,
        params: &[(Option<String>, SqlValue, bool)],
    ) -> CasResult<ExecResult> {
        self.wal.lock().unwrap().ensure_ready()?;
        let started = Instant::now();
        session.partial_out = None;
        cassql_types::datetime::set_session_dateformat(&session.date_format); // RT:
        let req_id = self.next_request_id.fetch_add(1, Ordering::SeqCst);
        self.diag.register_request(RequestInfo {
            session_id: session.session_id as i32,
            request_id: req_id,
            command: "RPC".to_string(),
            sql_text: format!("EXEC {}", proc_name),
            status: "running".to_string(),
            start_time: Utc::now(),
            wait_type: None,
            blocking_session_id: None,
            database_name: session.current_db.clone(),
        });

        let res = procedural::execute_procedure_call(self, session, proc_name, params);
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.diag.unregister_request(session.session_id as i32, req_id);

        self.wal.lock().unwrap().ensure_ready()?;
        match res {
            Ok(out) => {
                session.last_error = 0;
                self.diag
                    .record_query_stat(proc_name, elapsed_us, out.rows_affected as u64, true);
                Ok(out)
            }
            Err(e) => {
                self.diag.record_query_stat(proc_name, elapsed_us, 0, false);
                Err(e)
            }
        }
    }
}

// ============================================================================
// WAL Crash Recovery Apply Callbacks (Redo & Undo)
// ============================================================================

const WAL_DDL_SNAP_PREFIX: &str = "\u{1}DDL_SNAP_V1:";

#[derive(Serialize, Deserialize)]
struct WalDdlPayload {
    storage_key: String,
    snap: Vec<u8>,
    rows: Vec<(u64, u16, Vec<u8>)>,
}

fn encode_wal_ddl_payload(
    storage_key: String,
    snap: Vec<u8>,
    rows: Vec<(u64, u16, Vec<u8>)>,
) -> String {
    let payload = WalDdlPayload {
        storage_key: storage_key.clone(),
        snap,
        rows,
    };
    serde_json::to_string(&payload)
        .map(|j| format!("{}{}", WAL_DDL_SNAP_PREFIX, j))
        .unwrap_or(storage_key)
}

fn decode_wal_ddl_payload(raw: &str) -> Option<WalDdlPayload> {
    let json = raw.strip_prefix(WAL_DDL_SNAP_PREFIX)?;
    serde_json::from_str::<WalDdlPayload>(json).ok()
}

fn apply_wal_redo(catalog: &mut CatalogManager, rec: &WalRecord, idx: &mut RecIdx) -> CasResult<()> {
    match &rec.rtype {
        WalRecordType::Relocate {
            table, from_page_id, from_slot_id, to_page_id, to_slot_id, after, ..
        } => idx.relocate(
            catalog, table, RowId::new(*from_page_id, *from_slot_id), RowId::new(*to_page_id, *to_slot_id), after,
        )?,
        WalRecordType::CreateTable { table } => {
            if let Some(payload) = decode_wal_ddl_payload(table) {
                if catalog.find_table_by_storage_key(&payload.storage_key).is_none() {
                    if let Ok(r) = catalog.ddl_restore(&payload.snap) {
                        if let Some(t) = r.table {
                            let _ = rebuild_after_ddl_restore(catalog, &t, &[], r.recreated);
                            idx.invalidate(&t.storage_key);
                        }
                    }
                }
            }
        }
        WalRecordType::DropTable { table } => {
            let sk = decode_wal_ddl_payload(table)
                .map(|p| p.storage_key)
                .unwrap_or_else(|| table.clone());
            if let Some(t) = catalog.find_table_by_storage_key(&sk).cloned() {
                let _ = catalog.drop_table_in_db(&t.database, &t.schema, &t.name);
                idx.invalidate(&sk);
            } else if catalog.storage_ref().table_pages(&sk).is_ok() {
                let _ = catalog.storage().drop_table(&sk);
                idx.invalidate(&sk);
            }
        }
        WalRecordType::Insert { table, data } => {
            if catalog.storage_ref().table_pages(table).is_ok() {
                // Idempotent redo: skip if exact row already persisted on disk
                if idx.redo_needs_insert(catalog, table, data) {
                    let rid = catalog.storage().insert_row_returning_id(table, data.clone())?;
                    idx.add(table, data, rid);
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(data) {
                        let _ = catalog.storage().maintain_indexes_on_insert(table, &vals, rid);
                    }
                }
            }
        }
        WalRecordType::Update {
            table,
            page_id,
            slot_id,
            after,
            ..
        } => {
            let rid = RowId::new(*page_id, *slot_id);
            if let Ok(Some(cur)) = catalog.storage_ref().get_row(rid) {
                if &cur != after {
                    idx.table(catalog, table);
                    idx.remove(table, &cur, rid);
                    if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(&cur) {
                        let _ = catalog.storage().maintain_indexes_on_delete(table, &old_vals, rid);
                    }
                    if let Ok(new_rid) = catalog.storage().update_row(table, rid, after.clone()) {
                        idx.add(table, after, new_rid);
                        if let Ok(new_vals) = serde_json::from_slice::<Vec<SqlValue>>(after) {
                            let _ = catalog
                                .storage()
                                .maintain_indexes_on_insert(table, &new_vals, new_rid);
                        }
                    }
                }
            }
        }
        WalRecordType::Delete {
            table,
            page_id,
            slot_id,
            ..
        } => {
            let rid = RowId::new(*page_id, *slot_id);
            if let Ok(Some(cur)) = catalog.storage_ref().get_row(rid) {
                idx.table(catalog, table);
                idx.remove(table, &cur, rid);
                if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&cur) {
                    let _ = catalog.storage().maintain_indexes_on_delete(table, &vals, rid);
                }
                let _ = catalog.storage().delete_row(table, rid);
            }
        }
        _ => {}
    }
    Ok(())
}

fn apply_wal_undo(catalog: &mut CatalogManager, rec: &WalRecord, idx: &mut RecIdx) -> CasResult<()> {
    match &rec.rtype {
        WalRecordType::Relocate {
            table, from_page_id, from_slot_id, to_page_id, to_slot_id, before, ..
        } => idx.relocate(
            catalog, table, RowId::new(*to_page_id, *to_slot_id), RowId::new(*from_page_id, *from_slot_id), before,
        )?,
        WalRecordType::CreateTable { table } => {
            let sk = decode_wal_ddl_payload(table)
                .map(|p| p.storage_key)
                .unwrap_or_else(|| table.clone());
            if let Some(t) = catalog.find_table_by_storage_key(&sk).cloned() {
                let _ = catalog.drop_table_in_db(&t.database, &t.schema, &t.name);
                idx.invalidate(&sk);
            } else if catalog.storage_ref().table_pages(&sk).is_ok() {
                let _ = catalog.storage().drop_table(&sk);
                idx.invalidate(&sk);
            }
        }
        WalRecordType::DropTable { table } => {
            if let Some(payload) = decode_wal_ddl_payload(table) {
                if let Ok(r) = catalog.ddl_restore(&payload.snap) {
                    if let Some(t) = r.table {
                        let saved = vec![(payload.storage_key.clone(), payload.rows)];
                        let _ = rebuild_after_ddl_restore(catalog, &t, &saved, r.recreated);
                        idx.invalidate(&t.storage_key);
                    }
                }
            }
        }
        WalRecordType::Insert { table, data } => {
            if catalog.storage_ref().table_pages(table).is_ok() {
                // ultima linha igual (mesma escolha de antes: `rev().find`)
                let rid = idx.table(catalog, table).get(data).and_then(|v| v.iter().max().copied());
                if let Some(rid) = rid {
                    idx.remove(table, data, rid);
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(data) {
                        let _ = catalog.storage().maintain_indexes_on_delete(table, &vals, rid);
                    }
                    let _ = catalog.storage().delete_row(table, rid);
                }
            }
        }
        WalRecordType::Update {
            table,
            page_id,
            slot_id,
            before,
            ..
        } => {
            let rid = RowId::new(*page_id, *slot_id);
            if let Ok(Some(cur)) = catalog.storage_ref().get_row(rid) {
                idx.table(catalog, table);
                idx.remove(table, &cur, rid);
                if let Ok(cur_vals) = serde_json::from_slice::<Vec<SqlValue>>(&cur) {
                    let _ = catalog.storage().maintain_indexes_on_delete(table, &cur_vals, rid);
                }
                if let Ok(new_rid) = catalog.storage().update_row(table, rid, before.clone()) {
                    idx.add(table, before, new_rid);
                    if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(before) {
                        let _ = catalog
                            .storage()
                            .maintain_indexes_on_insert(table, &old_vals, new_rid);
                    }
                }
            }
        }
        WalRecordType::Delete { table, before, .. } => {
            idx.table(catalog, table);
            if let Ok(new_rid) = catalog.storage().insert_row_returning_id(table, before.clone()) {
                idx.add(table, before, new_rid);
                if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(before) {
                    let _ = catalog
                        .storage()
                        .maintain_indexes_on_insert(table, &old_vals, new_rid);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// ============================================================================
// Non-procedural Statement Dispatcher (Queries, DML, DDL, Txns, Security, Backup)
// ============================================================================

pub fn exec_non_procedural_statement(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    engine.wal.lock().unwrap().ensure_ready()?;
    // RT2: DDL dentro de transacao explicita guarda a imagem anterior do catalogo (e das linhas, no DROP TABLE).
    let pre = if session.current_txn.is_some() || session.implicit_transactions {
        ddl_pre_capture(engine, session, stmt)
    } else {
        None
    };
    exec_non_procedural_inner(engine, session, stmt, raw_sql, out)?;
    if let (Some((snaps, rows)), Some(tid)) = (pre, session.current_txn) {
        let _ = engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps, rows });
    }
    Ok(())
}

type DdlPre = (Vec<Vec<u8>>, Vec<(String, Vec<(u64, u16, Vec<u8>)>)>);

fn ddl_target(cur: &str, o: &ObjectName) -> Option<(String, String, String)> {
    let n = o.name();
    if o.parts.len() == 1 && (n.starts_with('#') || n.starts_with('@')) {
        return None;
    }
    Some((
        o.database().unwrap_or(cur).to_string(),
        o.schema().unwrap_or("dbo").to_string(),
        n.to_string(),
    ))
}

/// RT2: captura imagens para ROLLBACK de DDL. `rows_too` = guarda tambem as linhas (DROP TABLE / sp_rename).
/// ponytail: snapshot do catalogo por objeto; indices do storage sao reconciliados no restore; DDL nao vai ao WAL
/// (queda do servidor no meio da transacao nao desfaz DDL). Linhas copiadas na memoria: O(tabela) no DROP.
fn ddl_capture_targets(
    cat: &CatalogManager,
    targets: &[(String, String, String)],
    schemas_db: Option<&str>,
    rows_too: bool,
) -> DdlPre {
    let mut snaps = Vec::new();
    let mut rows = Vec::new();
    if let Some(db) = schemas_db {
        snaps.push(cat.ddl_capture_schemas(db));
    }
    for (db, schema, name) in targets {
        snaps.push(cat.ddl_capture(db, schema, name));
        if rows_too {
            if let Some(t) = cat.get_table_in_db(db, schema, name) {
                if let Ok(rs) = cat.storage_ref().scan_rows_with_ids(&t.storage_key) {
                    rows.push((
                        t.storage_key.clone(),
                        rs.into_iter().map(|(r, b)| (r.page_id, r.slot_id, b)).collect(),
                    ));
                }
            }
        }
    }
    (snaps, rows)
}

fn ddl_pre_capture(engine: &Engine, session: &SessionState, stmt: &Statement) -> Option<DdlPre> {
    let cur = session.current_db.as_str();
    let mut t: Vec<(String, String, String)> = Vec::new();
    let mut rows_too = false;
    let mut schemas_db: Option<&str> = None;
    match stmt {
        Statement::AlterTable { name, .. } => t.extend(ddl_target(cur, name)),
        Statement::DropTable { names, .. } => {
            rows_too = true;
            t.extend(names.iter().filter_map(|o| ddl_target(cur, o)));
        }
        Statement::CreateIndex { table, .. } => t.extend(ddl_target(cur, table)),
        Statement::DropIndex { table: Some(table), .. } => t.extend(ddl_target(cur, table)),
        Statement::CreateView { name, .. }
        | Statement::AlterView { name, .. }
        | Statement::CreateProcedure { name, .. }
        | Statement::AlterProcedure { name, .. }
        | Statement::CreateFunction { name, .. }
        | Statement::AlterFunction { name, .. }
        | Statement::CreateTrigger { name, .. }
        | Statement::AlterTrigger { name, .. }
        | Statement::CreateSequence { name, .. }
        | Statement::AlterSequence { name, .. }
        | Statement::CreateSynonym { name, .. }
        | Statement::DropSynonym { name, .. }
        | Statement::CreateType { name, .. } => t.extend(ddl_target(cur, name)),
        Statement::DropView { names, .. }
        | Statement::DropProcedure { names, .. }
        | Statement::DropFunction { names, .. }
        | Statement::DropTrigger { names, .. }
        | Statement::DropSequence { names, .. }
        | Statement::DropType { names, .. } => t.extend(names.iter().filter_map(|o| ddl_target(cur, o))),
        Statement::CreateSchema { .. } | Statement::DropSchema { .. } => schemas_db = Some(cur),
        Statement::AlterSchema { name, transfer } => {
            rows_too = true;
            if let Some((db, old_sch, obj_nm)) = ddl_target(cur, transfer) {
                t.push((db.clone(), old_sch, obj_nm.clone()));
                t.push((db, name.clone(), obj_nm));
            }
        }
        _ => return None,
    }
    let cat = engine.catalog.lock().unwrap();
    Some(ddl_capture_targets(&cat, &t, schemas_db, rows_too))
}

/// RT2: captura para `sp_rename` sob o lock de catalogo ja adquirido (sem janela drop-and-reacquire).
pub(crate) fn ddl_pre_capture_rename_locked(
    cat: &CatalogManager,
    cur: &str,
    old_name: &str,
    new_name: &str,
    kind: Option<&str>,
) -> DdlPre {
    let kind = kind.unwrap_or("OBJECT").trim().to_ascii_uppercase();
    let clean = old_name.replace(['[', ']'], "");
    let mut old_parts: Vec<&str> = clean.split('.').collect();
    if kind == "COLUMN" || kind == "INDEX" {
        old_parts.pop();
    }
    let (db, schema, name) = crate::eval::resolve_three_part_str(cur, &old_parts.join("."));
    let mut t = vec![(db.clone(), schema.clone(), name)];
    if kind == "OBJECT" || kind == "TABLE" {
        let nn = new_name.replace(['[', ']'], "");
        let nn = nn.rsplit('.').next().unwrap_or(&nn).to_string();
        t.push((db, schema, nn));
    }
    ddl_capture_targets(cat, &t, None, true)
}

fn exec_non_procedural_inner(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    sec::check_stmt(engine, session, stmt)?; // SEC: autorizacao (permissoes/roles/GRANT/DENY)
    match stmt {
        Statement::Insert { .. }
        | Statement::Update { .. }
        | Statement::Delete { .. }
        | Statement::Merge { .. }
        | Statement::TruncateTable { .. }
        | Statement::CreateDatabase { .. }
        | Statement::AttachDatabase { .. }
        | Statement::DropDatabase { .. }
        | Statement::CreateTable { .. }
        | Statement::AlterTable { .. }
        | Statement::DropTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::AlterIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::CreateView { .. }
        | Statement::AlterView { .. }
        | Statement::DropView { .. }
        | Statement::CreateSchema { .. }
        | Statement::AlterSchema { .. }
        | Statement::DropSchema { .. }
        | Statement::CreateProcedure { .. }
        | Statement::AlterProcedure { .. }
        | Statement::DropProcedure { .. }
        | Statement::CreateFunction { .. }
        | Statement::AlterFunction { .. }
        | Statement::DropFunction { .. }
        | Statement::CreateTrigger { .. }
        | Statement::AlterTrigger { .. }
        | Statement::DropTrigger { .. }
        | Statement::EnableDisableTrigger { .. }
        | Statement::CreateSequence { .. }
        | Statement::AlterSequence { .. }
        | Statement::DropSequence { .. }
        | Statement::CreateSynonym { .. }
        | Statement::DropSynonym { .. }
        | Statement::CreateType { .. }
        | Statement::DropType { .. }
        | Statement::CreateLogin { .. }
        | Statement::AlterLogin { .. }
        | Statement::DropLogin { .. }
        | Statement::CreateUser { .. }
        | Statement::AlterUser { .. }
        | Statement::DropUser { .. }
        | Statement::CreateRole { .. }
        | Statement::AlterRole { .. }
        | Statement::DropRole { .. }
        | Statement::CreateServerRole { .. }
        | Statement::AlterServerRole { .. }
        | Statement::DropServerRole { .. }
        | Statement::Permission { .. }
        | Statement::Backup { .. }
        | Statement::Restore { kind: RestoreKind::Database | RestoreKind::Log, .. }
        | Statement::Checkpoint { .. } => cassql_core::det::ensure_writable()?,
        Statement::Query(q) if query::leftmost_select_into(&q.body).is_some() => {
            cassql_core::det::ensure_writable()?;
        }
        _ => {}
    }
    // CTE como alvo: o statement reescrito passa de novo pelo `check_stmt` (UPDATE/DELETE na tabela base)
    if let Some(s) = rewrite_cte_dml(stmt)? {
        return exec_non_procedural_inner(engine, session, &s, raw_sql, out);
    }
    // Under SET IMPLICIT_TRANSACTIONS ON (e.g. JDBC setAutoCommit(false)), automatically begin
    // an open transaction before DML or DDL statements when no transaction is currently active.
    if session.implicit_transactions
        && session.current_txn.is_none()
        && matches!(
            stmt,
            Statement::Insert { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
                | Statement::Merge { .. }
                | Statement::TruncateTable { .. }
                | Statement::CreateTable { .. }
                | Statement::AlterTable { .. }
                | Statement::DropTable { .. }
                | Statement::CreateIndex { .. }
                | Statement::DropIndex { .. }
                | Statement::CreateView { .. }
                | Statement::AlterView { .. }
                | Statement::DropView { .. }
                | Statement::CreateSchema { .. }
                | Statement::AlterSchema { .. }
                | Statement::DropSchema { .. }
                | Statement::CreateProcedure { .. }
                | Statement::AlterProcedure { .. }
                | Statement::DropProcedure { .. }
                | Statement::CreateFunction { .. }
                | Statement::AlterFunction { .. }
                | Statement::DropFunction { .. }
                | Statement::CreateTrigger { .. }
                | Statement::AlterTrigger { .. }
                | Statement::DropTrigger { .. }
                | Statement::CreateSequence { .. }
                | Statement::DropSequence { .. }
                | Statement::CreateSynonym { .. }
                | Statement::DropSynonym { .. }
                | Statement::Permission { .. }
        )
    {
        exec_begin_tran(engine, session, out)?;
    }

    // RT: banco corrente em RESTORING/OFFLINE/SUSPECT recusa acesso a dados (927/942/926).
    if matches!(
        stmt,
        Statement::Query(_)
            | Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::Merge { .. }
            | Statement::TruncateTable { .. }
            | Statement::CreateTable { .. }
            | Statement::AlterTable { .. }
            | Statement::DropTable { .. }
    ) {
        check_database_open(engine, session, &session.current_db.clone(), false)?;
    }

    // RT: INSERT/UPDATE/DELETE sobre VIEW (trigger INSTEAD OF ou view simples de uma tabela).
    if matches!(
        stmt,
        Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
    ) && exec_view_dml(engine, session, stmt, out)?
    {
        return Ok(());
    }

    match stmt {
        Statement::Query(q) => {
            match execute_query_top(engine, session, q, &CteMap::new())? {
                QueryExecOutcome::ResultSet(mut rs) => {
                    if session.row_limit > 0 && rs.rows.len() > session.row_limit {
                        rs.rows.truncate(session.row_limit);
                    }
                    session.last_rowcount = rs.rows.len() as i64;
                    out.push_result_set(rs);
                }
                QueryExecOutcome::SelectInto {
                    rows_affected,
                    table,
                } => {
                    session.last_rowcount = rows_affected as i64;
                    out.rows_affected += rows_affected;
                    out.push_count(session, rows_affected);
                    out.message = format!("{} row(s) copied into '{}'.", rows_affected, table);
                }
                QueryExecOutcome::VarAssignOnly { rows_affected } => {
                    session.last_rowcount = rows_affected as i64;
                }
            }
            Ok(())
        }
        // --- DML ---
        Statement::Insert {
            ctes,
            table,
            columns,
            output,
            source,
        } => exec_insert(engine, session, ctes, table, columns, output.as_ref(), source, out),
        Statement::Update {
            ctes,
            top,
            target,
            assignments,
            output,
            from,
            where_clause,
        } => exec_update(
            engine,
            session,
            ctes,
            top.as_ref(),
            target,
            assignments,
            output.as_ref(),
            from,
            where_clause.as_ref(),
            out,
        ),
        Statement::Delete {
            ctes,
            top,
            target,
            output,
            from,
            where_clause,
        } => exec_delete(
            engine,
            session,
            ctes,
            top.as_ref(),
            target,
            output.as_ref(),
            from,
            where_clause.as_ref(),
            out,
        ),
        Statement::Merge {
            ctes,
            target,
            target_alias,
            source,
            on,
            clauses,
            output,
        } => exec_merge(
            engine,
            session,
            ctes,
            target,
            target_alias.as_deref(),
            source,
            on,
            clauses,
            output.as_ref(),
            out,
        ),
        Statement::TruncateTable { table } => exec_truncate(engine, session, table, out),
        // --- Transactions ---
        Statement::BeginTran { .. } => exec_begin_tran(engine, session, out),
        Statement::Commit { .. } => exec_commit_tran(engine, session, out),
        Statement::Rollback { name } => exec_rollback_tran(engine, session, name.as_deref(), out),
        Statement::SaveTran { name } => exec_save_tran(engine, session, name, out),
        // --- DDL ---
        Statement::CreateDatabase { name, .. } => {
            engine.catalog.lock().unwrap().create_database(name)?;
            let _ = engine.auth.set_database_owner(name, &session.login_name); // SEC: criador vira dbo
            out.message = format!("Database '{}' created.", name);
            Ok(())
        }
        Statement::AttachDatabase { name, files, rebuild_log } => {
            attach::exec_attach(engine, session, name, files, *rebuild_log, out)
        }
        Statement::AlterDatabase { name, action } => {
            exec_alter_database(engine, name, action, out)
        }
        Statement::AlterServerAffinity { cpus } => {
            let n = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
            if let Some(bad) = cpus.iter().flatten().find(|&&c| c >= n) {
                return Err(CasError::Sql {
                    number: 5833,
                    message: format!("The affinity mask specified is greater than the number of CPUs supported or licensed on this edition of SQL Server (CPU {}).", bad),
                });
            }
            engine.admin.lock().unwrap().set_process_affinity(cpus.as_deref())?;
            out.message = "Configuration option changed.".into();
            Ok(())
        }
        Statement::DropDatabase { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for name in names {
                if *if_exists && !cat.database_exists(name) {
                    continue;
                }
                cat.drop_database(name)?;
                let _ = engine.auth.drop_database_security(name); // SEC
                if session.current_db.eq_ignore_ascii_case(name) {
                    session.current_db = "master".to_string();
                    out.db_changed_to = Some("master".to_string());
                }
            }
            out.message = "Database(s) dropped.".into();
            Ok(())
        }
        Statement::Use { database } => {
            // RT: estado do banco (RESTORING/OFFLINE/SUSPECT), SINGLE_USER (924) e RESTRICTED_USER.
            check_database_open(engine, session, database, true)?;
            let canon = {
                let mut cat = engine.catalog.lock().unwrap();
                cat.set_current_database(database)?;
                cat.current_database().to_string()
            };
            session.current_db = canon.clone();
            engine
                .diag
                .update_session_database(session.session_id as i32, &canon);
            out.db_changed_to = Some(canon.clone());
            out.message = format!("Changed database context to '{}'.", canon);
            Ok(())
        }
        Statement::CreateTable {
            name,
            columns,
            constraints,
        } => exec_create_table(engine, session, name, columns, constraints, out).map_err(|e| {
            // RT: 2714 na origem (ERROR_NUMBER() em TRY/CATCH tambem enxerga).
            match classify_error(&e) {
                (2714, _, _, message) => CasError::Sql { number: 2714, message },
                _ => e,
            }
        }),
        Statement::AlterTable { name, actions } => {
            exec_alter_table(engine, session, name, actions, out)
        }
        Statement::DropTable { if_exists, names } => {
            exec_drop_table(engine, session, *if_exists, names, out)
        }
        Statement::CreateIndex {
            unique,
            clustered,
            name,
            table,
            columns,
            include,
            where_clause,
        } => exec_create_index(
            engine,
            session,
            *unique,
            *clustered,
            name,
            table,
            columns,
            include,
            where_clause.as_ref(),
            out,
        ),
        Statement::DropIndex {
            if_exists,
            name,
            table,
        } => exec_drop_index(engine, session, *if_exists, name, table.as_ref(), out),
        Statement::CreateView {
            or_alter,
            name,
            columns: _,
            query: _,
        } => exec_create_or_alter_view(engine, session, *or_alter, false, name, raw_sql, out),
        Statement::AlterView {
            name,
            columns: _,
            query: _,
        } => exec_create_or_alter_view(engine, session, false, true, name, raw_sql, out),
        Statement::DropView { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_view_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                cat.drop_view_in_db(&db, &schema, obj.name())?;
            }
            out.message = "View(s) dropped.".into();
            Ok(())
        }
        Statement::CreateSchema { name, .. } => {
            engine
                .catalog
                .lock()
                .unwrap()
                .create_schema_in_db(&session.current_db, name)?;
            out.message = format!("Schema '{}' created.", name);
            Ok(())
        }
        Statement::AlterSchema { name, transfer } => {
            let db = transfer
                .database()
                .unwrap_or(&session.current_db)
                .to_string();
            let src_schema = transfer.schema().unwrap_or("dbo").to_string();
            let obj_name = transfer.name().to_string();
            engine
                .catalog
                .lock()
                .unwrap()
                .transfer_object_schema_in_db(&db, name, &src_schema, &obj_name)?;
            out.message = format!("Transferred '{}.{}' to schema '{}'.", src_schema, obj_name, name);
            Ok(())
        }
        Statement::DropSchema { if_exists, name } => {
            let mut cat = engine.catalog.lock().unwrap();
            if *if_exists && !cat.schema_exists(&session.current_db, name) {
                return Ok(());
            }
            cat.drop_schema_in_db(&session.current_db, name)?;
            out.message = format!("Schema '{}' dropped.", name);
            Ok(())
        }
        Statement::CreateProcedure {
            or_alter,
            name,
            params,
            ..
        } => exec_create_or_alter_proc(engine, session, *or_alter, false, name, params, raw_sql, out),
        Statement::AlterProcedure { name, params, .. } => {
            exec_create_or_alter_proc(engine, session, false, true, name, params, raw_sql, out)
        }
        Statement::DropProcedure { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                if obj.parts.len() == 1 && obj.name().starts_with('#') {
                    if session.temp_procs.remove(&obj.name().to_ascii_lowercase()).is_none() && !*if_exists {
                        return Err(CasError::Sql {
                            number: 3701,
                            message: format!(
                                "Cannot drop the procedure '{}', because it does not exist or you do not have permission.",
                                obj.name()
                            ),
                        });
                    }
                    continue;
                }
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if cat.get_procedure_in_db(&db, &schema, obj.name()).is_none() {
                    if *if_exists {
                        continue;
                    }
                    // RT2: 3701 (antes 208)
                    return Err(CasError::Sql {
                        number: 3701,
                        message: format!(
                            "Cannot drop the procedure '{}', because it does not exist or you do not have permission.",
                            obj.name()
                        ),
                    });
                }
                cat.drop_procedure_in_db(&db, &schema, obj.name())?;
            }
            out.message = "Procedure(s) dropped.".into();
            Ok(())
        }
        Statement::CreateFunction {
            or_alter,
            name,
            params,
            returns,
            ..
        } => exec_create_or_alter_func(
            engine, session, *or_alter, false, name, params, returns, raw_sql, out,
        ),
        Statement::AlterFunction {
            name,
            params,
            returns,
            ..
        } => exec_create_or_alter_func(
            engine, session, false, true, name, params, returns, raw_sql, out,
        ),
        Statement::DropFunction { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_function_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                cat.drop_function_in_db(&db, &schema, obj.name())?;
            }
            out.message = "Function(s) dropped.".into();
            Ok(())
        }
        Statement::CreateTrigger {
            or_alter,
            name,
            table,
            timing,
            events,
            ..
        } => exec_create_or_alter_trigger(
            engine, session, *or_alter, false, name, table, *timing, events, raw_sql, out,
        ),
        Statement::AlterTrigger {
            name,
            table,
            timing,
            events,
            ..
        } => exec_create_or_alter_trigger(
            engine, session, false, true, name, table, *timing, events, raw_sql, out,
        ),
        Statement::DropTrigger { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_trigger_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                cat.drop_trigger_in_db(&db, &schema, obj.name())?;
            }
            out.message = "Trigger(s) dropped.".into();
            Ok(())
        }
        Statement::CreateSequence {
            name,
            data_type,
            start_with,
            increment_by,
            min_value,
            max_value,
            cycle,
            ..
        } => {
            let db = name.database().unwrap_or(&session.current_db).to_string();
            let schema = name.schema().unwrap_or("dbo").to_string();
            let start = start_with.unwrap_or(1);
            let inc = increment_by.unwrap_or(1);
            let min = min_value.unwrap_or(i64::MIN);
            let max = max_value.unwrap_or(i64::MAX);
            let seq = SequenceMeta {
                object_id: 0,
                database: db.clone(),
                schema,
                name: name.name().to_string(),
                data_type: data_type
                    .as_ref()
                    .map(data_type_to_string)
                    .unwrap_or_else(|| "bigint".into()),
                start_value: start,
                increment: inc,
                min_value: min,
                max_value: max,
                current_value: start,
                is_cycling: cycle.unwrap_or(false),
                has_generated: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            };
            engine
                .catalog
                .lock()
                .unwrap()
                .create_sequence_in_db(&db, seq)?;
            out.message = format!("Sequence '{}' created.", name.full_name());
            Ok(())
        }
        Statement::DropSequence { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_sequence_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                // RT2: sequence usada em DEFAULT de coluna => 3729.
                let sn = obj.name().to_ascii_lowercase();
                for t in cat.list_tables_in_db(&db, None) {
                    for c in &t.columns {
                        let d = c.default_expr.clone().unwrap_or_default().to_ascii_lowercase();
                        if (d.contains("next value for") || d.contains("next_value_for"))
                            && d.replace(['[', ']'], "").contains(&sn)
                        {
                            return Err(CasError::Sql {
                                number: 3729,
                                message: format!(
                                    "Cannot drop sequence '{}' because it is being referenced by object 'DF_{}_{}'.",
                                    obj.name(),
                                    t.name,
                                    c.name
                                ),
                            });
                        }
                    }
                }
                cat.drop_sequence_in_db(&db, &schema, obj.name())?;
            }
            out.message = "Sequence(s) dropped.".into();
            Ok(())
        }
        Statement::CreateSynonym { name, target } => {
            let db = name.database().unwrap_or(&session.current_db).to_string();
            let schema = name.schema().unwrap_or("dbo").to_string();
            engine.catalog.lock().unwrap().create_synonym_in_db(
                &db,
                &schema,
                name.name(),
                &target.full_name(),
            )?;
            out.message = format!("Synonym '{}' created.", name.full_name());
            Ok(())
        }
        Statement::DropSynonym { if_exists, name } => {
            let db = name.database().unwrap_or(&session.current_db).to_string();
            let schema = name.schema().unwrap_or("dbo").to_string();
            let mut cat = engine.catalog.lock().unwrap();
            if *if_exists && cat.get_synonym_in_db(&db, &schema, name.name()).is_none() {
                return Ok(());
            }
            cat.drop_synonym_in_db(&db, &schema, name.name())?;
            out.message = format!("Synonym '{}' dropped.", name.full_name());
            Ok(())
        }
        // --- Security ---
        // SEC: todo DDL de seguranca (LOGIN/USER/ROLE/GRANT/DENY/REVOKE/EXECUTE AS/REVERT) vive em sec.rs
        Statement::CreateLogin { .. }
        | Statement::AlterLogin { .. }
        | Statement::DropLogin { .. }
        | Statement::CreateUser { .. }
        | Statement::AlterUser { .. }
        | Statement::DropUser { .. }
        | Statement::CreateRole { .. }
        | Statement::AlterRole { .. }
        | Statement::CreateServerRole { .. }
        | Statement::AlterServerRole { .. }
        | Statement::DropServerRole { .. }
        | Statement::DropRole { .. }
        | Statement::Permission { .. }
        | Statement::ExecuteAs { .. }
        | Statement::Revert => sec::exec_security(engine, session, stmt, out),
        // SEC: CREATE/OPEN/CLOSE/DROP de MASTER KEY, CERTIFICATE, SYMMETRIC KEY
        Statement::CryptoDdl { verb, kind, name, words } => {
            sec::exec_crypto(engine, session, verb, kind, name, words, out)
        }
        Statement::Checkpoint { .. } => {
            {
                let mut cat = engine.catalog.lock().unwrap();
                engine.wal.lock().unwrap().flush()?;
                cat.flush_pending()?;
                cat.storage().checkpoint()?;
                if engine.txn.lock().unwrap().active_txns().is_empty() {
                    let mut wal = engine.wal.lock().unwrap();
                    wal.append(0, WalRecordType::Checkpoint)?;
                    wal.flush()?;
                }
            }
            out.message = "Checkpoint completed.".into();
            Ok(())
        }
        // --- Backup & Restore ---
        Statement::Backup {
            kind,
            database,
            to_disk,
            options,
        } => {
            // RT: BACKUP de banco RESTORING => 3142; OFFLINE/SUSPECT => 942/926.
            let restoring = {
                let cat = engine.catalog.lock().unwrap();
                cat.get_database(database)
                    .map(|d| (d.name.clone(), d.state == DatabaseState::Restoring))
            };
            if let Some((n, true)) = restoring {
                return Err(CasError::Sql {
                    number: 3142,
                    message: format!(
                        "The database '{}' cannot be backed up because it is in the middle of a restore (RESTORING).",
                        n
                    ),
                });
            }
            check_database_open(engine, session, database, false)?;
            exec_backup(engine, session, *kind, database, to_disk, options, out)
        }
        Statement::Restore {
            kind,
            database,
            from_disk,
            options,
        } => exec_restore(engine, session, *kind, database.as_deref(), from_disk, options, out),
        // RT: ENABLE/DISABLE TRIGGER name[,..] ON table | ALL ON table
        Statement::EnableDisableTrigger { enable, names, on } => {
            let mut cat = engine.catalog.lock().unwrap();
            if let Some(tbl) = on {
                let db = tbl.database().unwrap_or(&session.current_db).to_string();
                let schema = tbl.schema().unwrap_or("dbo").to_string();
                for t in cat.list_triggers_for_table(&db, &schema, tbl.name()) {
                    if names.is_empty() || names.iter().any(|n| n.name().eq_ignore_ascii_case(&t.name)) {
                        cat.set_trigger_disabled(&db, &t.schema, &t.name, !*enable)?;
                    }
                }
            } else {
                let db = session.current_db.clone();
                for n in names {
                    let schema = n.schema().unwrap_or("dbo").to_string();
                    cat.set_trigger_disabled(&db, &schema, n.name(), !*enable)?;
                }
            }
            out.message = if *enable { "Trigger(s) enabled." } else { "Trigger(s) disabled." }.into();
            Ok(())
        }
        // RT: ALTER INDEX ... REBUILD/REORGANIZE: reconstroi as arvores do storage a partir das linhas.
        // ponytail: DISABLE/SET sao aceitos sem efeito; REBUILD nao compacta paginas, so reindexa.
        Statement::AlterIndex { table, action, .. } => {
            if matches!(action.as_str(), "REBUILD" | "REORGANIZE") {
                let mut cat = engine.catalog.lock().unwrap();
                let db = table.database().unwrap_or(&session.current_db).to_string();
                let schema = table.schema().unwrap_or("dbo").to_string();
                let meta = cat
                    .get_table_in_db(&db, &schema, table.name())
                    .cloned()
                    .ok_or_else(|| CasError::Sql {
                        number: 1088,
                        message: format!(
                            "Cannot find the object \"{}\" because it does not exist or you do not have permissions.",
                            table.full_name()
                        ),
                    })?;
                let rows = cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?;
                for (rid, raw) in &rows {
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(raw) {
                        let _ = cat.storage().maintain_indexes_on_delete(&meta.storage_key, &vals, *rid);
                        cat.storage().maintain_indexes_on_insert(&meta.storage_key, &vals, *rid)?;
                    }
                }
            }
            out.message = "Index altered.".into();
            Ok(())
        }
        // CAT2: tipos definidos pelo usuário (alias e table type) guardados no catálogo.
        Statement::CreateType { name, base, not_null, table } => {
            let db = name.database().unwrap_or(&session.current_db).to_string();
            let schema = name.schema().unwrap_or("dbo").to_string();
            let mut cat = engine.catalog.lock().unwrap();
            let mut ut = UserTypeMeta {
                object_id: 0,
                table_object_id: 0,
                database: db.clone(),
                schema: schema.clone(),
                name: name.name().to_string(),
                base_type: String::new(),
                not_null: *not_null,
                is_table_type: false,
                columns: Vec::new(),
                constraints: Vec::new(),
                created_at_ms: 0,
            };
            if let Some((cdefs, cons)) = table {
                let (mut cols, cons) = convert_column_defs(&schema, name.name(), cdefs, cons);
                apply_alias_types(&cat, &db, cdefs, &mut cols);
                ut.is_table_type = true;
                ut.columns = cols;
                ut.constraints = cons;
            } else if let Some(dt) = base {
                if let AstDataType::Custom(o) = dt {
                    if SqlType::from_name(o.name()).is_none() {
                        return Err(CasError::Sql {
                            number: 15151,
                            message: format!("Cannot find the data type '{}', or you do not have permission.", o.full_name()),
                        });
                    }
                }
                ut.base_type = data_type_to_string(dt);
            }
            cat.create_user_type_in_db(&db, ut)?;
            out.message = format!("Type '{}' created.", name.full_name());
            Ok(())
        }
        Statement::DropType { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_user_type_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                // RT2: tipo (tabela) usado por parametro de procedure/funcao => 3732.
                let tn = obj.name().to_ascii_lowercase();
                let uses = |tname: &str| {
                    let t = tname.replace(['[', ']'], "").to_ascii_lowercase();
                    t == tn || t.ends_with(&format!(".{}", tn))
                };
                let dep = cat
                    .list_procedures_in_db(&db, None)
                    .into_iter()
                    .find(|p| p.params.iter().any(|x| uses(&x.type_name)))
                    .map(|p| p.name)
                    .or_else(|| {
                        cat.list_functions_in_db(&db, None)
                            .into_iter()
                            .find(|f| f.params.iter().any(|x| uses(&x.type_name)))
                            .map(|f| f.name)
                    });
                if let Some(d) = dep {
                    return Err(CasError::Sql {
                        number: 3732,
                        message: format!(
                            "Cannot drop type '{}' because it is being referenced by object '{}'. There may be other objects that reference this type.",
                            obj.name(),
                            d
                        ),
                    });
                }
                cat.drop_user_type_in_db(&db, &schema, obj.name())?;
            }
            out.message = "Type(s) dropped.".into();
            Ok(())
        }
        Statement::AlterSequence { name, restart, increment_by, min_value, max_value, cycle, .. } => {
            let db = name.database().unwrap_or(&session.current_db).to_string();
            let schema = name.schema().unwrap_or("dbo").to_string();
            engine.catalog.lock().unwrap().alter_sequence_in_db(
                &db, &schema, name.name(), *restart, *increment_by, *min_value, *max_value, *cycle,
            )?;
            out.message = format!("Sequence '{}' altered.", name.full_name());
            Ok(())
        }
        _ => Ok(()),
    }
}

// ============================================================================
// ACID Transaction Operations
// ============================================================================

fn exec_begin_tran(
    engine: &Engine,
    session: &mut SessionState,
    out: &mut ExecResult,
) -> CasResult<()> {
    if let Some(tid) = session.current_txn {
        let level = engine.txn.lock().unwrap().begin_nested(tid).map_err(deterministic_dml_error)?;
        session.trancount = level as usize;
    } else {
        let tid = engine.txn.lock().unwrap().begin_with_options(
            session.isolation_level,
            session.xact_abort,
            0,
        );
        engine.wal.lock().unwrap().append(tid.0, WalRecordType::Begin)?;
        engine.txn_spid.lock().unwrap().insert(tid.0, session.session_id as i32); // CAT2
        session.current_txn = Some(tid);
        session.trancount = 1;
    }
    out.message = "Transaction started.".into();
    Ok(())
}

fn exec_commit_tran(
    engine: &Engine,
    session: &mut SessionState,
    out: &mut ExecResult,
) -> CasResult<()> {
    let Some(tid) = session.current_txn else {
        return Err(CasError::Sql {
            number: 3902,
            message: "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION."
                .into(),
        });
    };
    session.trancount = commit_durable(engine, tid).map_err(deterministic_dml_error)?;
    if session.trancount == 0 {
        session.current_txn = None;
    }
    out.message = "Committed.".into();
    Ok(())
}

const WAL_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;

fn commit_durable(engine: &Engine, tid: TxnId) -> CasResult<usize> {
    let mut cat = engine.catalog.lock().unwrap();
    let txn = engine.txn.lock().unwrap();
    txn.commit_with(tid, || {
        engine.wal.lock().unwrap().flush()?;
        cat.storage().commit_catalog()?;
        cat.storage().commit_flush()?;
        cat.flush_pending()?;
        let mut wal = engine.wal.lock().unwrap();
        let result = wal.commit(tid.0);
        if wal.ensure_ready().is_err() {
            cat.storage().require_recovery();
        }
        result
    })?;
    let remaining = txn.trancount(tid) as usize;
    if remaining == 0 && cassql_core::det::is_active() {
        cat.storage().commit_raft_deletes(tid)?;
    }
    if remaining == 0 && txn.active_txns().is_empty() && !cassql_core::det::is_active() {
        // O commit já é definitivo. Falha de manutenção não autoriza repetir o lote.
        let checkpoint = (|| -> CasResult<()> {
            if engine.wal.lock().unwrap().len_bytes() > WAL_CHECKPOINT_BYTES {
                cat.storage().checkpoint()?;
                engine.wal.lock().unwrap().truncate()?;
            }
            engine.wal.lock().unwrap().append(0, WalRecordType::Checkpoint)?;
            Ok(())
        })();
        if let Err(e) = checkpoint {
            tracing::warn!(error = %e, "Falha no checkpoint após commit durável");
        }
    }
    Ok(remaining)
}

fn exec_save_tran(
    engine: &Engine,
    session: &mut SessionState,
    name: &str,
    out: &mut ExecResult,
) -> CasResult<()> {
    let Some(tid) = session.current_txn else {
        return Err(CasError::Sql {
            number: 628,
            message: "Cannot issue SAVE TRANSACTION when there is no active transaction.".into(),
        });
    };
    engine
        .txn
        .lock()
        .unwrap()
        .savepoint(tid, name.to_string()).map_err(deterministic_dml_error)?;
    engine.wal.lock().unwrap().append(
        tid.0,
        WalRecordType::Savepoint {
            name: name.to_string(),
        },
    )?;
    out.message = format!("Savepoint '{}' set.", name);
    Ok(())
}

fn exec_rollback_tran(
    engine: &Engine,
    session: &mut SessionState,
    name: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let Some(tid) = session.current_txn else {
        return Err(CasError::Sql {
            number: 3903,
            message: "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION."
                .into(),
        });
    };

    if let Some(sp_name) = name {
        // Check if `sp_name` is a savepoint on this transaction; if so, rollback ONLY to savepoint!
        let has_sp = engine
            .txn
            .lock()
            .unwrap()
            .get_transaction(tid)
            .map(|t| t.savepoints.iter().any(|s| s.eq_ignore_ascii_case(sp_name)))
            .unwrap_or(false);
        if has_sp {
            let exact_name = engine
                .txn
                .lock()
                .unwrap()
                .get_transaction(tid)
                .and_then(|t| {
                    t.savepoints
                        .iter()
                        .rev()
                        .find(|s| s.eq_ignore_ascii_case(sp_name))
                        .cloned()
                })
                .unwrap_or_else(|| sp_name.to_string());
            let mut cat = engine.catalog.lock().unwrap();
            engine.wal.lock().unwrap().ensure_ready()?;
            let entries = engine.txn.lock().unwrap().rollback_to(tid, &exact_name).map_err(deterministic_dml_error)?;
            apply_undo_entries(engine, tid, &mut cat, entries)?;
            cat.storage().commit_flush().map_err(deterministic_dml_error)?;
            {
                let mut wal = engine.wal.lock().unwrap();
                wal.append(tid.0, WalRecordType::RollbackTo { name: exact_name })?;
                wal.flush()?;
            }
            out.message = format!("Rolled back to savepoint '{}'.", sp_name);
            return Ok(());
        }
        if cassql_core::det::is_active() {
            return Err(CasError::Sql { number: 6401, message: "Savepoint não encontrado na transação Raft.".into() });
        }
    }

    // Full rollback of entire transaction
    rollback_full_txn(engine, tid)?;
    session.current_txn = None;
    session.trancount = 0;
    out.message = "Rolled back.".into();
    Ok(())
}

fn rollback_full_txn(engine: &Engine, tid: TxnId) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    engine.wal.lock().unwrap().ensure_ready()?;
    let entries = engine.txn.lock().unwrap().rollback(tid).map_err(deterministic_dml_error)?;
    apply_undo_entries(engine, tid, &mut cat, entries)?;
    // PERF: o desfazer ja esta em disco antes do registro Abort (sem isso, linhas nao confirmadas ja evictadas para o
    // arquivo de dados ficariam sem undo na recuperacao, pois uma transacao Abort nao e desfeita de novo).
    cat.storage().commit_flush().map_err(deterministic_dml_error)?;
    let mut wal = engine.wal.lock().unwrap();
    wal.append(tid.0, WalRecordType::Abort).map_err(deterministic_dml_error)?;
    wal.flush()?;
    Ok(())
}

fn deterministic_dml_error(error: CasError) -> CasError {
    if cassql_core::det::is_active() && !matches!(error, CasError::Storage(_) | CasError::Io(_)) {
        return CasError::Storage(format!("Falha de integridade na transação Raft: {error}"));
    }
    error
}

fn undo_insert_strict(cat: &mut CatalogManager, table: &str, rid: RowId) -> CasResult<()> {
    let missing = || CasError::Storage(format!("Linha ausente no undo de INSERT em {table}: {rid:?}"));
    let raw = cat.storage_ref().get_row(rid).map_err(deterministic_dml_error)?.ok_or_else(missing)?;
    let values: Vec<SqlValue> = serde_json::from_slice(&raw)
        .map_err(|error| deterministic_dml_error(error.into()))?;
    let storage = cat.storage();
    storage.maintain_indexes_on_delete(table, &values, rid).map_err(deterministic_dml_error)?;
    if !storage.delete_row(table, rid).map_err(deterministic_dml_error)? {
        return Err(missing());
    }
    Ok(())
}

type RowRemap = (String, (u64, u16), (u64, u16));
type SavedTableRows = (String, Vec<(u64, u16, Vec<u8>)>);

/// Replays `UndoEntry`s (already in reverse chronological order) against `StorageManager`
/// and maintains B-Tree indexes so rolled-back data is truly reverted on disk!
fn apply_undo_entries(engine: &Engine, tid: TxnId, cat: &mut CatalogManager, mut entries: Vec<UndoEntry>) -> CasResult<()> {
    // RT2: desfazer DELETE/UPDATE pode trocar o RowId da linha; as entradas restantes (e as do log da
    // transacao) que apontam para o RowId antigo sao reapontadas, senao a mesma linha tratada duas vezes
    // na transacao deixa fantasma / imagem errada.
    let mut remaps: Vec<RowRemap> = Vec::new();
    entries.reverse();
    while let Some(entry) = entries.pop() {
        match entry {
            UndoEntry::Insert { table, page_id, slot_id } if cassql_core::det::is_active() => {
                undo_insert_strict(cat, &table, RowId::new(page_id, slot_id))?;
            }
            UndoEntry::Update { table, page_id, slot_id, old_row } if cassql_core::det::is_active() => {
                let rid = RowId::new(page_id, slot_id);
                let current = cat.storage_ref().get_row(rid).map_err(deterministic_dml_error)?
                    .ok_or_else(|| CasError::Storage("linha ausente no undo de UPDATE Raft".into()))?;
                let current: Vec<SqlValue> = serde_json::from_slice(&current)?;
                cat.storage().maintain_indexes_on_delete(&table, &current, rid).map_err(deterministic_dml_error)?;
                let values: Vec<SqlValue> = serde_json::from_slice(&old_row)?;
                let restored = cat.storage().update_row(&table, rid, old_row).map_err(deterministic_dml_error)?;
                cat.storage().maintain_indexes_on_insert(&table, &values, restored).map_err(deterministic_dml_error)?;
                if restored != rid {
                    let old = (page_id, slot_id);
                    let new = (restored.page_id, restored.slot_id);
                    undo_remap(&mut entries, &table, old, new);
                    remaps.push((table, old, new));
                }
            }
            UndoEntry::Delete { table, page_id, slot_id, old_row } if cassql_core::det::is_active() => {
                let rid = RowId::new(page_id, slot_id);
                let values: Vec<SqlValue> = serde_json::from_slice(&old_row)?;
                cat.storage().restore_raft_delete(tid, &table, rid, &old_row).map_err(deterministic_dml_error)?;
                cat.storage().maintain_indexes_on_insert(&table, &values, rid).map_err(deterministic_dml_error)?;
            }
            UndoEntry::Insert {
                table,
                page_id,
                slot_id,
            } => {
                let rid = RowId::new(page_id, slot_id);
                if let Ok(Some(raw)) = cat.storage_ref().get_row(rid) {
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                        let _ = cat.storage().maintain_indexes_on_delete(&table, &vals, rid);
                    }
                }
                let _ = cat.storage().delete_row(&table, rid);
            }
            UndoEntry::Update {
                table,
                page_id,
                slot_id,
                old_row,
            } => {
                let rid = RowId::new(page_id, slot_id);
                if let Ok(Some(cur)) = cat.storage_ref().get_row(rid) {
                    if let Ok(cur_vals) = serde_json::from_slice::<Vec<SqlValue>>(&cur) {
                        let _ = cat.storage().maintain_indexes_on_delete(&table, &cur_vals, rid);
                    }
                }
                if let Ok(new_rid) = cat.storage().update_row(&table, rid, old_row.clone()) {
                    if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(&old_row) {
                        let _ = cat
                            .storage()
                            .maintain_indexes_on_insert(&table, &old_vals, new_rid);
                    }
                    if new_rid != rid {
                        undo_remap(&mut entries, &table, (page_id, slot_id), (new_rid.page_id, new_rid.slot_id));
                        remaps.push((table.clone(), (page_id, slot_id), (new_rid.page_id, new_rid.slot_id)));
                    }
                }
            }
            UndoEntry::Delete { table, page_id, slot_id, old_row } => {
                if let Ok(new_rid) = cat
                    .storage()
                    .insert_row_returning_id(&table, old_row.clone())
                {
                    if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(&old_row) {
                        let _ = cat
                            .storage()
                            .maintain_indexes_on_insert(&table, &old_vals, new_rid);
                    }
                    if new_rid != RowId::new(page_id, slot_id) {
                        undo_remap(&mut entries, &table, (page_id, slot_id), (new_rid.page_id, new_rid.slot_id));
                        remaps.push((table.clone(), (page_id, slot_id), (new_rid.page_id, new_rid.slot_id)));
                    }
                }
            }
            UndoEntry::CreateTable { schema, table } => {
                let _ = cat.drop_table(&schema, &table);
            }
            UndoEntry::DropTable { .. } => {}
            UndoEntry::Ddl { snaps, rows } => {
                for snap in snaps.iter().rev() {
                    if let Ok(r) = cat.ddl_restore(snap) {
                        if let Some(t) = r.table {
                            for (tb, o, n) in rebuild_after_ddl_restore(cat, &t, &rows, r.recreated) {
                                undo_remap(&mut entries, &tb, o, n);
                                remaps.push((tb, o, n));
                            }
                        }
                    }
                }
            }
        }
    }
    if !remaps.is_empty() {
        let txn = engine.txn.lock().unwrap();
        for (t, o, n) in remaps {
            txn.remap_undo_rows(tid, &t, o, n);
        }
    }
    Ok(())
}

/// RT2: reaponta entradas de undo pendentes de `old` para `new` (mesma tabela).
fn undo_remap(entries: &mut [UndoEntry], table: &str, old: (u64, u16), new: (u64, u16)) {
    for e in entries.iter_mut() {
        match e {
            UndoEntry::Insert { table: tb, page_id, slot_id }
            | UndoEntry::Update { table: tb, page_id, slot_id, .. }
            | UndoEntry::Delete { table: tb, page_id, slot_id, .. }
                if tb == table && *page_id == old.0 && *slot_id == old.1 =>
            {
                *page_id = new.0;
                *slot_id = new.1;
            }
            _ => {}
        }
    }
}

/// RT2: apos restaurar uma tabela cujo storage foi recriado vazio (DROP TABLE / sp_rename desfeitos):
/// reinsere as linhas guardadas e reconstroi os indices B-Tree a partir do catalogo.
fn rebuild_after_ddl_restore(
    cat: &mut CatalogManager,
    t: &TableMeta,
    rows: &[SavedTableRows],
    recreated: bool,
) -> Vec<RowRemap> {
    let mut remaps = Vec::new();
    let mut created_any = false;
    if !recreated {
        let wanted: HashSet<String> =
            t.indexes.iter().map(|i| format!("{}::{}", t.storage_key, i.name)).collect();
        for im in cat.storage_ref().list_table_indexes(&t.storage_key) {
            if !wanted.contains(&im.name) {
                let _ = cat.storage().drop_index(&im.name);
            }
        }
    }
    for idx in &t.indexes {
        if !recreated
            && cat
                .storage_ref()
                .get_index(&format!("{}::{}", t.storage_key, idx.name))
                .is_some()
        {
            continue;
        }
        created_any = true;
        let col_names: Vec<String> = idx.columns.iter().map(|c| c.name.clone()).collect();
        let col_idxs: Vec<usize> = col_names
            .iter()
            .filter_map(|cn| t.columns.iter().position(|mc| mc.name.eq_ignore_ascii_case(cn)))
            .collect();
        if col_idxs.is_empty() {
            continue;
        }
        let kind = if idx.is_unique {
            IndexKind::Unique
        } else if idx.is_clustered {
            IndexKind::Clustered
        } else if idx.filter_expr.is_some() {
            IndexKind::Filtered
        } else {
            IndexKind::Nonclustered
        };
        let mut sm = StorageIndexMeta::new(
            format!("{}::{}", t.storage_key, idx.name),
            t.storage_key.clone(),
            col_names,
            col_idxs,
            kind,
        );
        sm.unique = idx.is_unique;
        let _ = cat.storage().create_index(sm);
    }
    if recreated {
        if let Some((_, rs)) = rows.iter().find(|(k, _)| *k == t.storage_key) {
            for (op, os, raw) in rs {
                if let Ok(rid) = cat.storage().insert_row_returning_id(&t.storage_key, raw.clone()) {
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(raw) {
                        let _ = cat.storage().maintain_indexes_on_insert(&t.storage_key, &vals, rid);
                    }
                    if (rid.page_id, rid.slot_id) != (*op, *os) {
                        remaps.push((t.storage_key.clone(), (*op, *os), (rid.page_id, rid.slot_id)));
                    }
                }
            }
        }
    } else if created_any {
        if let Ok(existing) = cat.storage_ref().scan_rows_with_ids(&t.storage_key) {
            for (rid, raw) in existing {
                if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                    let _ = cat.storage().maintain_indexes_on_delete(&t.storage_key, &vals, rid);
                    let _ = cat.storage().maintain_indexes_on_insert(&t.storage_key, &vals, rid);
                }
            }
        }
    }
    remaps
}

fn trigger_ended_txn_error() -> CasError {
    CasError::Sql {
        number: 3609,
        message: "The transaction ended in the trigger. The batch has been aborted.".into(),
    }
}

/// RT2: ROLLBACK dentro de trigger => 3609 e o lote aborta. Um erro que o trigger levantou depois do
/// ROLLBACK (ex.: RAISERROR) ainda chega ao cliente, antes do 3609.
fn trigger_ended_batch_abort(session: &mut SessionState, prior: Option<CasError>) -> CasError {
    if let Some(e) = prior {
        if session.try_depth == 0 && !matches!(&e, CasError::Sql { number: 3609, .. }) {
            let mut acc = session.partial_out.take().unwrap_or_default();
            let ee = exec_error_from(session, &e);
            acc.events.push(ExecEvent::Error(ee));
            session.partial_out = Some(acc);
        }
    }
    session.batch_abort = true;
    trigger_ended_txn_error()
}

/// Runs a DML closure inside either the session's active explicit transaction OR an implicit
/// auto-commit transaction (which commits on `Ok` and rolls back atomically on `Err`!).
fn with_dml_txn<T, F>(engine: &Engine, session: &mut SessionState, f: F) -> CasResult<T>
where
    F: FnOnce(TxnId, &mut SessionState) -> CasResult<T>,
{
    if let Some(tid) = session.current_txn {
        // RT: atomicidade de statement dentro de BEGIN TRAN (erro desfaz so o statement).
        let mark = engine.txn.lock().unwrap().undo_mark(tid);
        let savepoint = "\u{1}raft_statement";
        if cassql_core::det::is_active() {
            engine.wal.lock().unwrap().append(tid.0, WalRecordType::Savepoint { name: savepoint.into() })?;
        }
        match f(tid, session) {
            Ok(v) => {
                if session.current_txn.is_none() {
                    // ROLLBACK dentro de trigger encerrou a transacao do usuario.
                    return Err(trigger_ended_batch_abort(session, None));
                }
                Ok(v)
            }
            Err(e) => {
                if session.current_txn.is_none() {
                    return Err(trigger_ended_batch_abort(session, Some(e)));
                }
                let mut cat = engine.catalog.lock().unwrap();
                if let Err(wal_error) = engine.wal.lock().unwrap().ensure_ready() {
                    return Err(if cassql_core::det::is_active() && matches!(e, CasError::Io(_) | CasError::Storage(_)) {
                        e
                    } else {
                        wal_error
                    });
                }
                let entries = engine.txn.lock().unwrap().rollback_since(tid, mark).map_err(deterministic_dml_error)?;
                apply_undo_entries(engine, tid, &mut cat, entries)?;
                if cassql_core::det::is_active() {
                    cat.storage().commit_flush().map_err(deterministic_dml_error)?;
                    engine.wal.lock().unwrap().append(tid.0, WalRecordType::RollbackTo { name: savepoint.into() })?;
                }
                Err(e)
            }
        }
    } else {
        let tid = engine.txn.lock().unwrap().begin_with_options(
            session.isolation_level,
            session.xact_abort,
            0,
        );
        engine.wal.lock().unwrap().append(tid.0, WalRecordType::Begin)?;
        engine.txn_spid.lock().unwrap().insert(tid.0, session.session_id as i32); // CAT2
        // RT: durante o statement a transacao automatica fica visivel na sessao (ROLLBACK em trigger).
        session.current_txn = Some(tid);
        session.trancount = 1;
        let res = f(tid, session);
        let rolled_back_inside = session.current_txn.is_none();
        session.current_txn = None;
        session.trancount = 0;
        if rolled_back_inside {
            return Err(trigger_ended_batch_abort(session, res.err()));
        }
        match res {
            Ok(val) => {
                if let Err(e) = commit_durable(engine, tid) {
                    // O WAL pode ter confirmado antes de uma falha ao liberar reservas Raft.
                    if cassql_core::det::is_active()
                        && engine.txn.lock().unwrap().state(tid) == Some(cassql_txn::TxnState::Committed)
                    {
                        return Err(deterministic_dml_error(e));
                    }
                    engine.wal.lock().unwrap().ensure_ready()?;
                    rollback_full_txn(engine, tid)?;
                    return Err(deterministic_dml_error(e));
                }
                Ok(val)
            }
            Err(err) => {
                // WAL indeterminado: preservar a falha original e não publicar Abort.
                if cassql_core::det::is_active() && matches!(err, CasError::Io(_) | CasError::Storage(_))
                    && engine.wal.lock().unwrap().ensure_ready().is_err()
                {
                    return Err(err);
                }
                rollback_full_txn(engine, tid)?;
                Err(err)
            }
        }
    }
}

// ============================================================================
// Real DML: INSERT, UPDATE, DELETE, MERGE, TRUNCATE + Constraints + Triggers
// ============================================================================

fn eval_dml_ctes(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
) -> CasResult<CteMap> {
    let mut map = CteMap::new();
    for cte in ctes {
        let mut rs = execute_query_with_outer(engine, session, &cte.query, &map, None)?;
        for (i, cname) in cte.columns.iter().enumerate() {
            if let Some(tc) = rs.columns.get_mut(i) {
                tc.name = cname.clone();
            }
        }
        map.insert(cte.name.to_ascii_lowercase(), rs);
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments)]
fn exec_insert(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    table: &ObjectName,
    columns: &[String],
    output: Option<&OutputClause>,
    source: &InsertSource,
    out: &mut ExecResult,
) -> CasResult<()> {
    let cte_map = eval_dml_ctes(engine, session, ctes)?;
    let raw_name = table.name();
    let is_temp = table.parts.len() == 1
        && (raw_name.starts_with('#') || raw_name.starts_with('@'));

    // Collect source rows as Vec<Vec<Option<SqlValue>>> (None means DEFAULT)
    let source_rows: Vec<Vec<Option<SqlValue>>> = match source {
        InsertSource::DefaultValues => vec![Vec::new()],
        InsertSource::Values(expr_rows) => {
            let empty_row = RowContext::empty();
            let mut out_rows = Vec::with_capacity(expr_rows.len());
            for erow in expr_rows {
                let mut vals = Vec::with_capacity(erow.len());
                for e in erow {
                    if matches!(e, Expr::Default) {
                        vals.push(None);
                    } else {
                        vals.push(Some(eval_expr(engine, session, e, &empty_row, &cte_map, None)?));
                    }
                }
                out_rows.push(vals);
            }
            out_rows
        }
        InsertSource::Query(q) => {
            let rs = execute_query_with_outer(engine, session, q, &cte_map, None)?;
            rs.rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect()
        }
        InsertSource::Exec(exec_stmt) => {
            let mut sub_out = ExecResult::default();
            procedural::exec_single_statement(
                engine,
                session,
                &Statement::Exec(exec_stmt.clone()),
                None,
                &mut sub_out,
            )?;
            let rs = sub_out.result_sets.into_iter().next().unwrap_or_default();
            rs.rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect()
        }
    };

    if is_temp {
        let tkey = raw_name.to_ascii_lowercase();
        let meta = session
            .temp_tables
            .get(&tkey)
            .map(|(m, _)| m.clone())
            .ok_or_else(|| CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", raw_name),
            })?;
        let mut inserted_rows = Vec::new();
        // RT2: PK/UNIQUE/CHECK/NOT NULL em #temp e @tabela; o statement e atomico (erro desfaz as linhas ja postas).
        let orig_len = session.temp_tables.get(&tkey).map(|(_, r)| r.len()).unwrap_or(0);
        for src_row in source_rows {
            let step = (|| -> CasResult<Vec<SqlValue>> {
                let built = build_row_for_insert(engine, session, &meta, columns, &src_row, true)?;
                let existing = session.temp_tables.get(&tkey).map(|(_, r)| r.clone()).unwrap_or_default();
                validate_temp_row(engine, session, &meta, &existing, &built)?;
                Ok(built)
            })();
            let built = match step {
                Ok(b) => b,
                Err(e) => {
                    if let Some((_, rows_vec)) = session.temp_tables.get_mut(&tkey) {
                        rows_vec.truncate(orig_len);
                    }
                    return Err(e);
                }
            };
            if let Some((_, rows_vec)) = session.temp_tables.get_mut(&tkey) {
                rows_vec.push(built.clone());
            }
            inserted_rows.push(built);
        }
        let cnt = inserted_rows.len();
        session.last_rowcount = cnt as i64;
        if let Some(oc) = output {
            emit_output_clause(engine, session, oc, &meta, &inserted_rows, &[], out)?;
        }
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) inserted.", cnt);
        return Ok(());
    }

    // Regular catalog table
    let meta = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl_name) = resolve_object_with_synonym(&cat, &session.current_db, table);
        cat.get_table_in_db(&db, &schema, &tbl_name)
            .cloned()
            .ok_or_else(|| CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", table.full_name()),
            })?
    };

    // RT: INSTEAD OF INSERT substitui a operacao (nada e gravado na tabela).
    if has_triggers(engine, &meta, CatTriggerEvent::Insert, CatTriggerTiming::InsteadOf) {
        let mut rows = Vec::with_capacity(source_rows.len());
        for src_row in &source_rows {
            rows.push(build_row_for_insert(engine, session, &meta, columns, src_row, false)?);
        }
        let cnt = rows.len();
        with_dml_txn(engine, session, |_tid, sess| {
            fire_triggers(
                engine,
                sess,
                &meta,
                CatTriggerEvent::Insert,
                CatTriggerTiming::InsteadOf,
                &rows,
                &[],
                out,
            )
        })?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) inserted.", cnt);
        return Ok(());
    }

    let inserted_rows = with_dml_txn(engine, session, |tid, sess| {
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        let deterministic = cassql_core::det::is_active();
        let record_undo = |rid: RowId| {
            engine.txn.lock().unwrap().record_undo(
                tid,
                UndoEntry::Insert {
                    table: meta.storage_key.clone(),
                    page_id: rid.page_id,
                    slot_id: rid.slot_id,
                },
            )
        };
        lm.acquire(
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if deterministic { LockMode::Exclusive } else { LockMode::IntentExclusive },
            cassql_core::det::lock_timeout_ms(5000),
        )?;

        let mut inserted = Vec::with_capacity(source_rows.len());
        for src_row in &source_rows {
            let built = build_row_for_insert(engine, sess, &meta, columns, src_row, false)?;
            validate_row_constraints(engine, sess, &meta, &built, None)?;
            let row_bytes = serde_json::to_vec(&built)?;

            let (rid, v_before, v_after) = {
                let mut cat = engine.catalog.lock().unwrap();
                let v_before = cat.storage_ref().table_version(&meta.storage_key);
                let rid = cat
                    .storage()
                    .insert_row_returning_id(&meta.storage_key, row_bytes.clone())
                    .map_err(deterministic_dml_error)?;
                if deterministic {
                    // Registre o undo antes dos índices, do lock da linha e do WAL.
                    record_undo(rid).or_else(|error| {
                        undo_insert_strict(&mut cat, &meta.storage_key, rid)?;
                        Err(deterministic_dml_error(error))
                    })?;
                }
                if let Err(e) = cat
                    .storage()
                    .maintain_indexes_on_insert(&meta.storage_key, &built, rid)
                {
                    if !deterministic {
                        let _ = cat.storage().delete_row(&meta.storage_key, rid);
                    }
                    return Err(e);
                }
                (rid, v_before, cat.storage_ref().table_version(&meta.storage_key))
            };
            // PERF: conjuntos de chaves PK/UNIQUE/FK seguem em dia sem reconstruir (a proxima linha do lote os usa).
            perf_keys_after_insert(engine, &meta.storage_key, v_before, v_after, &built, rid);

            lm.acquire(
                tid,
                LockResource::Row(meta.storage_key.clone(), rid.page_id, rid.slot_id),
                LockMode::Exclusive,
                cassql_core::det::lock_timeout_ms(5000),
            )?;

            engine.wal.lock().unwrap().append(
                tid.0,
                WalRecordType::Insert {
                    table: meta.storage_key.clone(),
                    data: row_bytes,
                },
            )?;
            if !deterministic {
                record_undo(rid)?;
            }

            inserted.push(built);
        }
        // RT: OUTPUT e triggers AFTER rodam dentro da transacao do statement (ROLLBACK no trigger desfaz o INSERT).
        if let Some(oc) = output {
            emit_output_clause(engine, sess, oc, &meta, &inserted, &[], out)?;
        }
        if !inserted.is_empty() {
            fire_triggers(
                engine,
                sess,
                &meta,
                CatTriggerEvent::Insert,
                CatTriggerTiming::After,
                &inserted,
                &[],
                out,
            )?;
        }
        Ok(inserted)
    })?;

    let cnt = inserted_rows.len();
    session.last_rowcount = cnt as i64;
    out.rows_affected += cnt;
    out.push_count(session, cnt);
    out.message = format!("{} row(s) inserted.", cnt);
    Ok(())
}

fn build_row_for_insert(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    col_list: &[String],
    src_vals: &[Option<SqlValue>],
    is_temp: bool,
) -> CasResult<Vec<SqlValue>> {
    let identity_insert_on = session
        .identity_insert_table
        .as_deref()
        .map(|t| {
            t.eq_ignore_ascii_case(&format!("{}.{}", meta.schema, meta.name))
                || t.eq_ignore_ascii_case(&meta.name)
        })
        .unwrap_or(false);

    // Map target column index -> Option<SqlValue> (None = default/auto)
    let mut mapped: Vec<Option<Option<SqlValue>>> = vec![None; meta.columns.len()];

    if src_vals.is_empty() && col_list.is_empty() {
        // DEFAULT VALUES
    } else if col_list.is_empty() {
        if identity_insert_on && meta.columns.iter().any(|c| c.is_identity) {
            return Err(CasError::Sql {
                number: 8101,
                message: format!(
                    "An explicit value for the identity column in table '{}' can only be specified when a column list is used and IDENTITY_INSERT is ON.",
                    meta.name
                ),
            });
        }
        // Positional insert: if table has an IDENTITY column and IDENTITY_INSERT is OFF, skip identity column
        let target_indices: Vec<usize> = meta
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.computed_expr.is_none() && (!c.is_identity || identity_insert_on)
            })
            .map(|(i, _)| i)
            .collect();
        if src_vals.len() != target_indices.len() {
            return Err(CasError::Sql {
                number: 213,
                message: format!(
                    "Column name or number of supplied values does not match table definition '{}' (expected {}, got {}).",
                    meta.name,
                    target_indices.len(),
                    src_vals.len()
                ),
            });
        }
        for (val, col_idx) in src_vals.iter().zip(target_indices) {
            mapped[col_idx] = Some(val.clone());
        }
    } else {
        if src_vals.len() != col_list.len() {
            return Err(CasError::Sql {
                number: 110,
                message: "There are fewer or more columns in the INSERT statement than values specified in the VALUES clause.".into(),
            });
        }
        for (cname, val) in col_list.iter().zip(src_vals.iter()) {
            let idx = meta
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(cname))
                .ok_or_else(|| CasError::Sql {
                    number: 207,
                    message: format!("Invalid column name '{}'.", cname),
                })?;
            if meta.columns[idx].is_identity && !identity_insert_on {
                return Err(CasError::Sql {
                    number: 544,
                    message: format!(
                        "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
                        meta.name
                    ),
                });
            }
            mapped[idx] = Some(val.clone());
        }
    }

    let empty_row = RowContext::empty();
    let empty_ctes = CteMap::new();
    let mut row = vec![SqlValue::Null; meta.columns.len()];

    for (idx, col) in meta.columns.iter().enumerate() {
        if col.computed_expr.is_some() {
            continue;
        }
        let target_ty = parse_sql_type_str(&col.type_name);
        let raw_val = match &mapped[idx] {
            Some(Some(v)) => {
                if col.is_identity {
                    if let Ok(n) = v.to_i64() {
                        session.last_identity = Some(SqlValue::I64(n));
                        session.scope_identity = Some(SqlValue::I64(n));
                        // RT: IDENTITY_INSERT com valor alem do contador avanca o seed (evita PK duplicada).
                        if !is_temp {
                            let mut cat = engine.catalog.lock().unwrap();
                            let cur = cat
                                .get_table_in_db(&meta.database, &meta.schema, &meta.name)
                                .and_then(|t| t.columns.iter().find(|c| c.is_identity))
                                .map(|c| (c.identity_has_generated, c.identity_current, c.identity_increment));
                            if let Some((generated, current, inc)) = cur {
                                let beyond = !generated
                                    || (inc > 0 && n > current)
                                    || (inc < 0 && n < current);
                                if beyond {
                                    let _ = cat.reseed_identity(&meta.database, &meta.schema, &meta.name, n);
                                }
                            }
                        }
                    }
                }
                v.clone()
            }
            Some(None) | None => {
                if col.is_identity {
                    let next_id = if is_temp {
                        let cur = session
                            .temp_tables
                            .get(&meta.name.to_ascii_lowercase())
                            .map(|(_, rows)| {
                                col.identity_seed + (rows.len() as i64) * col.identity_increment
                            })
                            .unwrap_or(col.identity_seed);
                        cur
                    } else {
                        engine.catalog.lock().unwrap().next_identity_in_db(
                            &meta.database,
                            &meta.schema,
                            &meta.name,
                        )?
                    };
                    let id_val = SqlValue::I64(next_id);
                    session.last_identity = Some(id_val.clone());
                    session.scope_identity = Some(id_val.clone());
                    id_val
                } else if let Some(ref def_sql) = col.default_expr {
                    eval_sql_scalar_expr(engine, session, def_sql, &empty_row)?
                } else {
                    SqlValue::Null
                }
            }
        };

        let coerced = if raw_val.is_null() {
            SqlValue::Null
        } else {
            check_truncation(meta, &col.name, &raw_val, &target_ty)?;
            let raw_val = eval::check_native_type(&col.type_name, raw_val)?; // P3: json / vector(n)
            implicit_convert(&raw_val, &target_ty)?
        };
        row[idx] = coerced;
    }

    // Evaluate computed columns
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(meta.name.clone()),
            column_name: c.name.clone(),
        })
        .collect();
    for (idx, col) in meta.columns.iter().enumerate() {
        if let Some(ref csql) = col.computed_expr {
            let rctx = RowContext {
                columns: bindings.clone(),
                values: row.clone(),
                outer: None,
            };
            let v = eval_sql_scalar_expr(engine, session, csql, &rctx)?;
            row[idx] = v;
        }
    }

    let _ = empty_ctes;
    Ok(row)
}

/// RT: erro 2628 quando o valor excede o tamanho declarado da coluna (char/varchar/nchar/nvarchar/binary).
fn check_truncation(
    meta: &TableMeta,
    col: &str,
    val: &SqlValue,
    ty: &SqlType,
) -> CasResult<()> {
    let (limit, len, text) = match (ty, val) {
        (SqlType::VarChar { max: Some(m) }, SqlValue::String(s))
        | (SqlType::NVarChar { max: Some(m) }, SqlValue::String(s)) => (*m, s.chars().count(), Some(s)),
        (SqlType::Char { len: m }, SqlValue::String(s))
        | (SqlType::NChar { len: m }, SqlValue::String(s)) => (*m, s.chars().count(), Some(s)),
        (SqlType::VarBinary { max: Some(m) }, SqlValue::Bytes(b)) => (*m, b.len(), None),
        (SqlType::Binary { len: m }, SqlValue::Bytes(b)) => (*m, b.len(), None),
        _ => return Ok(()),
    };
    if len <= limit {
        return Ok(());
    }
    let trunc = match text {
        Some(s) => format!(" Truncated value: '{}'.", s.chars().take(limit).collect::<String>()),
        None => String::new(),
    };
    Err(CasError::Sql {
        number: 2628,
        message: format!(
            "String or binary data would be truncated in table '{}.{}.{}', column '{}'.{}",
            meta.database, meta.schema, meta.name, col, trunc
        ),
    })
}

fn eval_sql_scalar_expr(
    engine: &Engine,
    session: &mut SessionState,
    expr_sql: &str,
    row: &RowContext<'_>,
) -> CasResult<SqlValue> {
    // PERF: DEFAULT / coluna computada: expressao parseada uma vez (cache) em vez de a cada linha.
    if let Some(expr) = parse_scalar_cached(engine, expr_sql)? {
        return eval_expr(engine, session, &expr, row, &CteMap::new(), None);
    }
    Ok(SqlValue::Null)
}

/// RT2: NOT NULL / PK / UNIQUE / CHECK para #temp e variaveis de tabela (FK nao existe em temp).
fn validate_temp_row(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    existing: &[Vec<SqlValue>],
    row: &[SqlValue],
) -> CasResult<()> {
    let collation = session.collation;
    for (i, col) in meta.columns.iter().enumerate() {
        if !col.nullable && row.get(i).map(|v| v.is_null()).unwrap_or(true) {
            return Err(CasError::Sql {
                number: 515,
                message: format!(
                    "Cannot insert the value NULL into column '{}', table '{}'; column does not allow nulls.",
                    col.name, meta.name
                ),
            });
        }
    }
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding { table_alias: Some(meta.name.clone()), column_name: c.name.clone() })
        .collect();
    for c in &meta.constraints {
        if c.is_disabled {
            continue;
        }
        match &c.kind {
            ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => {
                let is_pk = matches!(c.kind, ConstraintKind::PrimaryKey { .. });
                let idxs: Vec<usize> = columns
                    .iter()
                    .filter_map(|cn| meta.columns.iter().position(|mc| mc.name.eq_ignore_ascii_case(cn)))
                    .collect();
                let tuple: Vec<SqlValue> =
                    idxs.iter().map(|&i| row.get(i).cloned().unwrap_or(SqlValue::Null)).collect();
                if is_pk && tuple.iter().any(|v| v.is_null()) {
                    return Err(CasError::Sql {
                        number: 515,
                        message: format!("Cannot insert NULL into PRIMARY KEY constraint '{}'.", c.name),
                    });
                }
                let dup = existing.iter().any(|ev| {
                    idxs.iter().zip(tuple.iter()).all(|(&ci, nv)| {
                        sql_value_eq_for_grouping(ev.get(ci).unwrap_or(&SqlValue::Null), nv, collation)
                    })
                });
                if dup {
                    return Err(CasError::Sql {
                        number: 2627,
                        message: format!(
                            "Violation of {} constraint '{}'. Cannot insert duplicate key in object '{}'. The duplicate key value is ({}).",
                            if is_pk { "PRIMARY KEY" } else { "UNIQUE KEY" },
                            c.name,
                            meta.name,
                            tuple
                                .iter()
                                .map(|v| if v.is_null() { "<NULL>".to_string() } else { v.to_string_repr() })
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    });
                }
            }
            ConstraintKind::Check { expr_sql } => {
                let parsed = parse_sql(&format!("SELECT {}", preprocess_sql(expr_sql)))?;
                if let Some(Statement::Query(q)) = parsed.into_iter().next() {
                    if let SetExpr::Select(sel) = q.body {
                        if let Some(SelectItem::Expr { expr, .. }) = sel.projection.into_iter().next() {
                            let rctx = RowContext { columns: bindings.clone(), values: row.to_vec(), outer: None };
                            if eval_predicate(engine, session, &expr, &rctx, &CteMap::new(), None)? == SqlBool::False {
                                return Err(CasError::Sql {
                                    number: 547,
                                    message: format!(
                                        "The statement conflicted with the CHECK constraint \"{}\". The conflict occurred in table \"{}\".",
                                        c.name, meta.name
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Validates NOT NULL, PRIMARY KEY, UNIQUE, CHECK, and outgoing FOREIGN KEY constraints for a row.
fn validate_row_constraints(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    row: &[SqlValue],
    ignore_rid: Option<RowId>,
) -> CasResult<()> {
    let collation = session.collation;

    // 1. NOT NULL checks
    for (i, col) in meta.columns.iter().enumerate() {
        if !col.nullable && row.get(i).map(|v| v.is_null()).unwrap_or(true) {
            return Err(CasError::Sql {
                number: 515,
                message: format!(
                    "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls.",
                    col.name, meta.schema, meta.name
                ),
            });
        }
    }

    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(meta.name.clone()),
            column_name: c.name.clone(),
        })
        .collect();

    // 2. Table constraints (PK, UNIQUE, CHECK, FK)
    for c in &meta.constraints {
        if c.is_disabled {
            continue;
        }
        match &c.kind {
            ConstraintKind::PrimaryKey { columns, .. }
            | ConstraintKind::Unique { columns, .. } => {
                let is_pk = matches!(c.kind, ConstraintKind::PrimaryKey { .. });
                let col_idxs: Vec<usize> = columns
                    .iter()
                    .filter_map(|cn| {
                        meta.columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                    })
                    .collect();
                let new_tuple: Vec<SqlValue> = col_idxs
                    .iter()
                    .map(|&i| row.get(i).cloned().unwrap_or(SqlValue::Null))
                    .collect();
                if is_pk && new_tuple.iter().any(|v| v.is_null()) {
                    return Err(CasError::Sql {
                        number: 515,
                        message: format!(
                            "Cannot insert NULL into PRIMARY KEY constraint '{}'.",
                            c.name
                        ),
                    });
                }
                // PERF: sonda no conjunto de chaves em memoria (antes: scan + JSON de TODA a tabela por linha => O(n^2)).
                if perf_key_exists(
                    engine,
                    &meta.storage_key,
                    &col_idxs,
                    collation,
                    &new_tuple,
                    true,
                    ignore_rid,
                )? {
                    return Err(CasError::Sql {
                        number: 2627,
                        message: format!(
                            "Violation of {} constraint '{}'. Cannot insert duplicate key in object '{}.{}'. The duplicate key value is ({}).",
                            if is_pk { "PRIMARY KEY" } else { "UNIQUE KEY" },
                            c.name,
                            meta.schema,
                            meta.name,
                            new_tuple
                                .iter()
                                .map(|v| if v.is_null() { "<NULL>".to_string() } else { v.to_string_repr() })
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    });
                }
            }
            ConstraintKind::Check { expr_sql } => {
                // PERF: expressao parseada uma vez (cache), nao a cada linha.
                if let Some(expr) = parse_scalar_cached(engine, expr_sql)? {
                    let rctx = RowContext {
                        columns: bindings.clone(),
                        values: row.to_vec(),
                        outer: None,
                    };
                    let res = eval_predicate(engine, session, &expr, &rctx, &CteMap::new(), None)?;
                    // SQL CHECK fails ONLY on SqlBool::False (Unknown/NULL passes!)
                    if res == SqlBool::False {
                        return Err(CasError::Sql {
                            number: 547,
                            message: format!(
                                "The statement conflicted with the CHECK constraint \"{}\". The conflict occurred in table \"{}.{}\".",
                                c.name, meta.schema, meta.name
                            ),
                        });
                    }
                }
            }
            ConstraintKind::ForeignKey {
                columns,
                ref_schema,
                ref_table,
                ref_columns,
                ..
            } => {
                let fk_vals: Vec<SqlValue> = columns
                    .iter()
                    .map(|cn| {
                        meta.columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                            .and_then(|i| row.get(i))
                            .cloned()
                            .unwrap_or(SqlValue::Null)
                    })
                    .collect();
                // SQL Server: if ANY FK column is NULL, FK check is skipped
                if fk_vals.iter().any(|v| v.is_null()) {
                    continue;
                }

                let ref_meta = {
                    let cat = engine.catalog.lock().unwrap();
                    cat.get_table_in_db(&meta.database, ref_schema, ref_table)
                        .cloned()
                        .ok_or_else(|| CasError::Sql {
                            number: 547,
                            message: format!(
                                "FOREIGN KEY '{}' references missing table '{}.{}'.",
                                c.name, ref_schema, ref_table
                            ),
                        })?
                };

                let target_ref_cols: Vec<String> = if ref_columns.is_empty() {
                    ref_meta
                        .columns
                        .iter()
                        .filter(|mc| mc.is_pk)
                        .map(|mc| mc.name.clone())
                        .collect()
                } else {
                    ref_columns.clone()
                };
                let ref_idxs: Vec<usize> = target_ref_cols
                    .iter()
                    .filter_map(|cn| {
                        ref_meta
                            .columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                    })
                    .collect();

                // PERF: existencia da chave na tabela pai por conjunto de chaves em memoria (antes: scan do pai por linha).
                // `zip` truncava ao menor tamanho; mantido: usa so os pares coluna-pai/valor existentes.
                let n = ref_idxs.len().min(fk_vals.len());
                let found = perf_key_exists(
                    engine,
                    &ref_meta.storage_key,
                    &ref_idxs[..n],
                    collation,
                    &fk_vals[..n],
                    false,
                    None,
                )?;
                if !found {
                    return Err(CasError::Sql {
                        number: 547,
                        message: format!(
                            "The INSERT or UPDATE statement conflicted with the FOREIGN KEY constraint \"{}\". The conflict occurred in table \"{}.{}\".",
                            c.name, ref_schema, ref_table
                        ),
                    });
                }
            }
            ConstraintKind::Default { .. } => {}
        }
    }

    Ok(())
}

fn update_indexed_row(
    engine: &Engine,
    tid: TxnId,
    sk: &str,
    rid: RowId,
    old_bytes: &[u8],
    old_vals: &[SqlValue],
    new_vals: &[SqlValue],
) -> CasResult<()> {
    let new_bytes = serde_json::to_vec(new_vals)?;
    let mut cat = engine.catalog.lock().unwrap();
    let v_before = cat.storage_ref().table_version(sk);
    let new_rid = cat.storage().update_row(sk, rid, new_bytes.clone()).map_err(deterministic_dml_error)?;
    // Registrar antes dos índices e do WAL: uma falha em qualquer um exige desfazer a linha.
    let txn = engine.txn.lock().unwrap();
    if new_rid != rid {
        txn.remap_undo_rows(tid, sk, (rid.page_id, rid.slot_id), (new_rid.page_id, new_rid.slot_id));
    }
    txn.record_undo(tid, UndoEntry::Update {
        table: sk.to_string(),
        page_id: new_rid.page_id,
        slot_id: new_rid.slot_id,
        old_row: old_bytes.to_vec(),
    }).map_err(deterministic_dml_error)?;
    drop(txn);
    cat.storage().maintain_indexes_on_delete(sk, old_vals, rid).map_err(deterministic_dml_error)?;
    cat.storage().maintain_indexes_on_insert(sk, new_vals, new_rid).map_err(deterministic_dml_error)?;
    let record = if new_rid == rid {
        WalRecordType::Update {
            table: sk.to_string(),
            page_id: rid.page_id,
            slot_id: rid.slot_id,
            before: old_bytes.to_vec(),
            after: new_bytes,
        }
    } else {
        WalRecordType::Relocate {
            table: sk.to_string(),
            from_page_id: rid.page_id,
            from_slot_id: rid.slot_id,
            to_page_id: new_rid.page_id,
            to_slot_id: new_rid.slot_id,
            before: old_bytes.to_vec(),
            after: new_bytes,
        }
    };
    engine.wal.lock().unwrap().append(tid.0, record)?;
    let v_after = cat.storage_ref().table_version(sk);
    drop(cat);
    perf_keys_after_update(engine, sk, v_before, v_after, old_vals, new_vals, rid, new_rid);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_update(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    top: Option<&TopClause>,
    target: &ObjectName,
    assignments: &[Assignment],
    output: Option<&OutputClause>,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let cte_map = eval_dml_ctes(engine, session, ctes)?;
    let raw_name = target.name();
    let top_limit = eval_top_limit(engine, session, top, &cte_map)?;
    let limit = rowcount_limit(session, top_limit);

    // Temp table / table variable update
    if target.parts.len() == 1 && (raw_name.starts_with('#') || raw_name.starts_with('@')) {
        let tkey = raw_name.to_ascii_lowercase();
        let (meta, mut rows) = session
            .temp_tables
            .get(&tkey)
            .cloned()
            .ok_or_else(|| CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", raw_name),
            })?;
        let bindings: Vec<ColumnBinding> = meta
            .columns
            .iter()
            .map(|c| ColumnBinding {
                table_alias: Some(meta.name.clone()),
                column_name: c.name.clone(),
            })
            .collect();
        let mut deleted_rows = Vec::new();
        let mut inserted_rows = Vec::new();
        let mut updated_cnt = 0usize;
        for row in &mut rows {
            if let Some(lim) = limit {
                if updated_cnt >= lim {
                    break;
                }
            }
            let mut rctx = RowContext {
                columns: bindings.clone(),
                values: row.clone(),
                outer: None,
            };
            // CAT2: `UPDATE #t SET .. FROM outra_tabela x WHERE x.k = #t.k` (SMO DiscoverDependencies):
            // a FROM é avaliada por linha com a linha da #temp como contexto externo; usa a 1ª linha casada.
            // ponytail: sem produto cartesiano/ordem; várias linhas casadas => só a primeira (como o SQL Server, indeterminado).
            if !from.is_empty() {
                let joined = eval_from_and_where(engine, session, from, where_clause, &cte_map, Some(&rctx))?;
                // a própria #temp listada na FROM (`UPDATE #t1 SET .. FROM #t1 JOIN ..`) deve ser a MESMA linha
                let self_alias = find_alias_in_from(from, raw_name).unwrap_or_else(|| raw_name.to_string());
                let self_pos: Vec<Option<usize>> = meta
                    .columns
                    .iter()
                    .map(|mc| {
                        joined.bindings.iter().position(|b| {
                            b.column_name.eq_ignore_ascii_case(&mc.name)
                                && b.table_alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(&self_alias))
                        })
                    })
                    .collect();
                let in_from = self_pos.iter().all(|p| p.is_some()) && !self_pos.is_empty();
                let cur = row.clone();
                let Some(first) = joined.rows.into_iter().find(|jr| {
                    !in_from
                        || self_pos.iter().enumerate().all(|(ci, p)| {
                            let a = &jr[p.unwrap()];
                            let b = &cur[ci];
                            (a.is_null() && b.is_null()) || a == b
                        })
                }) else {
                    continue;
                };
                rctx.columns.extend(joined.bindings);
                rctx.values.extend(first);
            } else if let Some(wc) = where_clause {
                if !eval_bool(engine, session, wc, &rctx, &cte_map, None)? {
                    continue;
                }
            }
            let old_row = row.clone();
            let new_row = apply_update_assignments(engine, session, &meta, &old_row, &rctx, assignments, &cte_map)?;
            *row = new_row.clone();
            deleted_rows.push(old_row);
            inserted_rows.push(new_row);
            updated_cnt += 1;
        }
        session.temp_tables.insert(tkey, (meta.clone(), rows));
        session.last_rowcount = updated_cnt as i64;
        if let Some(oc) = output {
            emit_output_clause(engine, session, oc, &meta, &inserted_rows, &deleted_rows, out)?;
        }
        out.rows_affected += updated_cnt;
        out.push_count(session, updated_cnt);
        out.message = format!("{} row(s) updated.", updated_cnt);
        return Ok(());
    }

    // Resolve target table (handles `UPDATE alias SET ... FROM tbl alias JOIN ...`!)
    let (meta, target_alias) = resolve_dml_target_table(engine, session, target, from)?;

    // RT: colunas atribuidas, para `IF UPDATE(col)` / COLUMNS_UPDATED() dentro do trigger.
    let assigned_cols: HashSet<String> = assignments
        .iter()
        .map(|a| a.target.name().to_ascii_lowercase())
        .filter(|n| !n.starts_with('@'))
        .collect();
    let prev_trigger_cols = session.trigger_cols.replace(assigned_cols);

    // RT: INSTEAD OF UPDATE substitui a operacao.
    if has_triggers(engine, &meta, CatTriggerEvent::Update, CatTriggerTiming::InsteadOf) {
        let all_rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };
        let matches = collect_dml_matches(
            engine, session, &meta, &target_alias, all_rows, from, where_clause, &cte_map, limit,
        )?;
        let mut old_rows = Vec::new();
        let mut new_rows = Vec::new();
        for (_rid, _b, old_vals, rctx) in matches {
            let nv = apply_update_assignments(engine, session, &meta, &old_vals, &rctx, assignments, &cte_map)?;
            old_rows.push(old_vals);
            new_rows.push(nv);
        }
        let cnt = new_rows.len();
        let r = with_dml_txn(engine, session, |_tid, sess| {
            fire_triggers(
                engine, sess, &meta, CatTriggerEvent::Update, CatTriggerTiming::InsteadOf, &new_rows, &old_rows, out,
            )
        });
        session.trigger_cols = prev_trigger_cols;
        r?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) updated.", cnt);
        return Ok(());
    }

    let update_res = with_dml_txn(engine, session, |tid, sess| {
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        lm.acquire(
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive },
            cassql_core::det::lock_timeout_ms(5000),
        )?;

        let all_target_rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };

        // Determine matching (RowId, old_vals, joined_RowContext)
        let matches = collect_dml_matches(
            engine,
            sess,
            &meta,
            &target_alias,
            all_target_rows,
            from,
            where_clause,
            &cte_map,
            limit,
        )?;

        let mut del_out = Vec::with_capacity(matches.len());
        let mut ins_out = Vec::with_capacity(matches.len());

        for (rid, old_bytes, old_vals, rctx) in matches {
            lm.acquire(
                tid,
                LockResource::Row(meta.storage_key.clone(), rid.page_id, rid.slot_id),
                LockMode::Exclusive,
                cassql_core::det::lock_timeout_ms(5000),
            )?;

            let new_vals =
                apply_update_assignments(engine, sess, &meta, &old_vals, &rctx, assignments, &cte_map)?;
            validate_row_constraints(engine, sess, &meta, &new_vals, Some(rid))?;
            update_indexed_row(engine, tid, &meta.storage_key, rid, &old_bytes, &old_vals, &new_vals)?;

            // Enforce incoming FK ON UPDATE referential actions (NO ACTION / CASCADE / SET NULL / SET DEFAULT)
            enforce_incoming_fk_on_update(engine, sess, tid, &meta, &old_vals, &new_vals, 0)?;

            del_out.push(old_vals);
            ins_out.push(new_vals);
        }

        if let Some(oc) = output {
            emit_output_clause(engine, sess, oc, &meta, &ins_out, &del_out, out)?;
        }
        if !ins_out.is_empty() {
            fire_triggers(
                engine,
                sess,
                &meta,
                CatTriggerEvent::Update,
                CatTriggerTiming::After,
                &ins_out,
                &del_out,
                out,
            )?;
        }
        Ok((del_out, ins_out))
    });
    session.trigger_cols = prev_trigger_cols;
    let (_deleted_rows, inserted_rows) = update_res?;

    let cnt = inserted_rows.len();
    session.last_rowcount = cnt as i64;
    out.rows_affected += cnt;
    out.push_count(session, cnt);
    out.message = format!("{} row(s) updated.", cnt);
    Ok(())
}

fn apply_update_assignments(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    old_vals: &[SqlValue],
    rctx: &RowContext<'_>,
    assignments: &[Assignment],
    ctes: &CteMap,
) -> CasResult<Vec<SqlValue>> {
    let mut new_vals = old_vals.to_vec();
    if new_vals.len() < meta.columns.len() {
        new_vals.resize(meta.columns.len(), SqlValue::Null);
    }
    for assign in assignments {
        let col_name = assign.target.name();
        if col_name.starts_with('@') {
            // RT: `UPDATE t SET @v = col` atribui a variavel (ultima linha vence, como no SQL Server).
            let rhs = eval_expr(engine, session, &assign.value, rctx, ctes, None)?;
            let key = col_name.to_ascii_lowercase();
            let cur = session.variables.get(&key).cloned().unwrap_or(SqlValue::Null);
            let next = apply_assign_op(&cur, assign.op, &rhs)?;
            session.variables.insert(key, next);
            continue;
        }
        let idx = meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(col_name))
            .ok_or_else(|| CasError::Sql {
                number: 207,
                message: format!("Invalid column name '{}'.", col_name),
            })?;
        let target_ty = parse_sql_type_str(&meta.columns[idx].type_name);
        let rhs = if matches!(assign.value, Expr::Default) {
            if let Some(ref def_sql) = meta.columns[idx].default_expr {
                eval_sql_scalar_expr(engine, session, def_sql, rctx)?
            } else {
                SqlValue::Null
            }
        } else {
            eval_expr(engine, session, &assign.value, rctx, ctes, None)?
        };
        let computed = apply_assign_op(&new_vals[idx], assign.op, &rhs)?;
        new_vals[idx] = if computed.is_null() {
            SqlValue::Null
        } else {
            check_truncation(meta, &meta.columns[idx].name, &computed, &target_ty)?;
            let computed = eval::check_native_type(&meta.columns[idx].type_name, computed)?; // P3
            implicit_convert(&computed, &target_ty)?
        };
    }

    // Recompute any computed columns
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(meta.name.clone()),
            column_name: c.name.clone(),
        })
        .collect();
    for (idx, col) in meta.columns.iter().enumerate() {
        if let Some(ref csql) = col.computed_expr {
            let cctx = RowContext {
                columns: bindings.clone(),
                values: new_vals.clone(),
                outer: None,
            };
            new_vals[idx] = eval_sql_scalar_expr(engine, session, csql, &cctx)?;
        }
    }
    Ok(new_vals)
}

#[allow(clippy::too_many_arguments)]
fn exec_delete(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    top: Option<&TopClause>,
    target: &ObjectName,
    output: Option<&OutputClause>,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let cte_map = eval_dml_ctes(engine, session, ctes)?;
    let raw_name = target.name();
    let top_limit = eval_top_limit(engine, session, top, &cte_map)?;
    let limit = rowcount_limit(session, top_limit);

    if target.parts.len() == 1 && (raw_name.starts_with('#') || raw_name.starts_with('@')) {
        let tkey = raw_name.to_ascii_lowercase();
        let (meta, rows) = session
            .temp_tables
            .get(&tkey)
            .cloned()
            .ok_or_else(|| CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", raw_name),
            })?;
        let bindings: Vec<ColumnBinding> = meta
            .columns
            .iter()
            .map(|c| ColumnBinding {
                table_alias: Some(meta.name.clone()),
                column_name: c.name.clone(),
            })
            .collect();
        let mut kept = Vec::new();
        let mut deleted = Vec::new();
        for row in rows {
            let under_limit = limit.map(|l| deleted.len() < l).unwrap_or(true);
            let rctx = RowContext {
                columns: bindings.clone(),
                values: row.clone(),
                outer: None,
            };
            let matches = under_limit
                && match where_clause {
                    Some(wc) => eval_bool(engine, session, wc, &rctx, &cte_map, None)?,
                    None => true,
                };
            if matches {
                deleted.push(row);
            } else {
                kept.push(row);
            }
        }
        let cnt = deleted.len();
        session.temp_tables.insert(tkey, (meta.clone(), kept));
        session.last_rowcount = cnt as i64;
        if let Some(oc) = output {
            emit_output_clause(engine, session, oc, &meta, &[], &deleted, out)?;
        }
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) deleted.", cnt);
        return Ok(());
    }

    let (meta, target_alias) = resolve_dml_target_table(engine, session, target, from)?;

    // RT: INSTEAD OF DELETE substitui a operacao.
    if has_triggers(engine, &meta, CatTriggerEvent::Delete, CatTriggerTiming::InsteadOf) {
        let all_rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };
        let matches = collect_dml_matches(
            engine, session, &meta, &target_alias, all_rows, from, where_clause, &cte_map, limit,
        )?;
        let old_rows: Vec<Vec<SqlValue>> = matches.into_iter().map(|(_, _, v, _)| v).collect();
        let cnt = old_rows.len();
        with_dml_txn(engine, session, |_tid, sess| {
            fire_triggers(
                engine, sess, &meta, CatTriggerEvent::Delete, CatTriggerTiming::InsteadOf, &[], &old_rows, out,
            )
        })?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) deleted.", cnt);
        return Ok(());
    }

    let deleted_rows = with_dml_txn(engine, session, |tid, sess| {
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        lm.acquire(
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive },
            cassql_core::det::lock_timeout_ms(5000),
        )?;

        let all_target_rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };

        let matches = collect_dml_matches(
            engine,
            sess,
            &meta,
            &target_alias,
            all_target_rows,
            from,
            where_clause,
            &cte_map,
            limit,
        )?;

        let lock_row = |rid: RowId| {
            lm.acquire(
                tid,
                LockResource::Row(meta.storage_key.clone(), rid.page_id, rid.slot_id),
                LockMode::Exclusive,
                cassql_core::det::lock_timeout_ms(5000),
            )
        };
        let delete_record = |rid: RowId, before: &[u8]| WalRecordType::Delete {
            table: meta.storage_key.clone(), page_id: rid.page_id, slot_id: rid.slot_id, before: before.to_vec(),
        };
        let deterministic = cassql_core::det::is_active();
        if deterministic && !matches.is_empty() {
            for (rid, _, _, _) in &matches {
                lock_row(*rid)?;
            }
            let mut wal = engine.wal.lock().unwrap();
            // Sincroniza a instrução inteira antes de permitir que a página ou o índice mudem.
            let persisted = matches.iter().try_for_each(|(rid, before, _, _)| {
                wal.append(tid.0, delete_record(*rid, before)).map(|_| ())
            }).and_then(|()| wal.flush());
            if let Err(error) = persisted {
                wal.require_recovery("WAL de DELETE Raft em estado indeterminado.".into());
                return Err(deterministic_dml_error(error));
            }
        }

        let mut del_out = Vec::with_capacity(matches.len());
        for (rid, old_bytes, old_vals, _) in matches {
            // Check incoming foreign key references (enforce NO ACTION or perform CASCADE/SET NULL)
            enforce_incoming_fk_on_delete(engine, sess, tid, &meta, &old_vals)?;
            if !deterministic {
                lock_row(rid)?;
            }
            let (v_before, v_after) = {
                let mut cat = engine.catalog.lock().unwrap();
                let v_before = cat.storage_ref().table_version(&meta.storage_key);
                let indexed = cat.storage().maintain_indexes_on_delete(&meta.storage_key, &old_vals, rid);
                if deterministic {
                    indexed.map_err(deterministic_dml_error)?;
                    cat.storage().reserve_raft_delete(tid, &meta.storage_key, rid).map_err(deterministic_dml_error)?;
                } else {
                    cat.storage().delete_row(&meta.storage_key, rid)?;
                }
                (v_before, cat.storage_ref().table_version(&meta.storage_key))
            };
            // PERF: conjuntos de chaves UNIQUE seguem em dia (os demais reconstroem na proxima consulta).
            perf_keys_after_delete(engine, &meta.storage_key, v_before, v_after, &old_vals, rid);

            if !deterministic {
                engine.wal.lock().unwrap().append(tid.0, delete_record(rid, &old_bytes))?;
            }
            engine.txn.lock().unwrap().record_undo(
                tid,
                UndoEntry::Delete {
                    table: meta.storage_key.clone(),
                    page_id: rid.page_id,
                    slot_id: rid.slot_id,
                    old_row: old_bytes,
                },
            ).map_err(deterministic_dml_error)?;
            del_out.push(old_vals);
        }

        if let Some(oc) = output {
            emit_output_clause(engine, sess, oc, &meta, &[], &del_out, out)?;
        }
        if !del_out.is_empty() {
            fire_triggers(
                engine,
                sess,
                &meta,
                CatTriggerEvent::Delete,
                CatTriggerTiming::After,
                &[],
                &del_out,
                out,
            )?;
        }
        Ok(del_out)
    })?;

    let cnt = deleted_rows.len();
    session.last_rowcount = cnt as i64;
    out.rows_affected += cnt;
    out.push_count(session, cnt);
    out.message = format!("{} row(s) deleted.", cnt);
    Ok(())
}

fn enforce_incoming_fk_on_delete(
    engine: &Engine,
    session: &mut SessionState,
    tid: TxnId,
    parent_meta: &TableMeta,
    parent_row: &[SqlValue],
) -> CasResult<()> {
    let collation = session.collation;
    let all_tables = {
        let cat = engine.catalog.lock().unwrap();
        cat.list_tables_in_db(&parent_meta.database, None)
    };

    for child_tbl in all_tables {
        for c in &child_tbl.constraints {
            if c.is_disabled {
                continue;
            }
            if let ConstraintKind::ForeignKey {
                columns,
                ref_schema,
                ref_table,
                ref_columns,
                on_delete,
                ..
            } = &c.kind
            {
                if !(ref_schema.eq_ignore_ascii_case(&parent_meta.schema)
                    && ref_table.eq_ignore_ascii_case(&parent_meta.name))
                {
                    continue;
                }
                let parent_ref_cols: Vec<String> = if ref_columns.is_empty() {
                    parent_meta
                        .columns
                        .iter()
                        .filter(|mc| mc.is_pk)
                        .map(|mc| mc.name.clone())
                        .collect()
                } else {
                    ref_columns.clone()
                };
                let parent_vals: Vec<SqlValue> = parent_ref_cols
                    .iter()
                    .map(|cn| {
                        parent_meta
                            .columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                            .and_then(|i| parent_row.get(i))
                            .cloned()
                            .unwrap_or(SqlValue::Null)
                    })
                    .collect();
                let child_col_idxs: Vec<usize> = columns
                    .iter()
                    .filter_map(|cn| {
                        child_tbl
                            .columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                    })
                    .collect();

                // PERF: sonda no conjunto de chaves do filho; so varre a tabela filha se existe alguma linha que referencia
                // (antes: scan + JSON do filho inteiro por linha pai apagada). NULL no pai nunca casa (cv nao-nulo).
                let nfk = child_col_idxs.len().min(parent_vals.len());
                if nfk > 0 {
                    if parent_vals[..nfk].iter().any(|v| v.is_null()) {
                        continue;
                    }
                    if !perf_key_exists(
                        engine,
                        &child_tbl.storage_key,
                        &child_col_idxs[..nfk],
                        collation,
                        &parent_vals[..nfk],
                        false,
                        None,
                    )? {
                        continue;
                    }
                }
                let child_rows = {
                    let cat = engine.catalog.lock().unwrap();
                    cat.storage_ref().scan_rows_with_ids(&child_tbl.storage_key)?
                };
                let referencing: Vec<(RowId, Vec<u8>, Vec<SqlValue>)> = child_rows
                    .into_iter()
                    .filter_map(|(rid, raw)| {
                        let vals: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
                        let fk_matches = child_col_idxs.iter().zip(parent_vals.iter()).all(
                            |(&ci, pv)| {
                                let cv = vals.get(ci).unwrap_or(&SqlValue::Null);
                                !cv.is_null() && sql_value_eq_for_grouping(cv, pv, collation)
                            },
                        );
                        if fk_matches {
                            Some((rid, raw, vals))
                        } else {
                            None
                        }
                    })
                    .collect();

                if referencing.is_empty() {
                    continue;
                }

                match on_delete {
                    CatRefAction::NoAction => {
                        return Err(CasError::Sql {
                            number: 547,
                            message: format!(
                                "The DELETE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in table \"{}.{}\".",
                                c.name, child_tbl.schema, child_tbl.name
                            ),
                        });
                    }
                    CatRefAction::Cascade => {
                        for (crid, craw, cvals) in referencing {
                            let mut cat = engine.catalog.lock().unwrap();
                            cat.storage().delete_row(&child_tbl.storage_key, crid)?;
                            engine.txn.lock().unwrap().record_undo(
                                tid,
                                UndoEntry::Delete {
                                    table: child_tbl.storage_key.clone(),
                                    page_id: crid.page_id,
                                    slot_id: crid.slot_id,
                                    old_row: craw.clone(),
                                },
                            )?;
                            cat.storage().maintain_indexes_on_delete(&child_tbl.storage_key, &cvals, crid)?;
                            engine.wal.lock().unwrap().append(tid.0, WalRecordType::Delete {
                                table: child_tbl.storage_key.clone(),
                                page_id: crid.page_id,
                                slot_id: crid.slot_id,
                                before: craw,
                            })?;
                        }
                    }
                    CatRefAction::SetNull | CatRefAction::SetDefault => {
                        for (crid, craw, mut cvals) in referencing {
                            let old_cvals = cvals.clone();
                            for &ci in &child_col_idxs {
                                cvals[ci] = if *on_delete == CatRefAction::SetDefault {
                                    if let Some(ref def_sql) = child_tbl.columns[ci].default_expr {
                                        eval_sql_scalar_expr(
                                            engine,
                                            session,
                                            def_sql,
                                            &RowContext::empty(),
                                        )?
                                    } else {
                                        SqlValue::Null
                                    }
                                } else {
                                    SqlValue::Null
                                };
                            }
                            validate_row_constraints(engine, session, &child_tbl, &cvals, Some(crid))?;
                            update_indexed_row(engine, tid, &child_tbl.storage_key, crid, &craw, &old_cvals, &cvals)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Enforces incoming foreign key `ON UPDATE` referential actions (`NO ACTION`, `CASCADE`, `SET NULL`,
/// `SET DEFAULT`) after a parent row has been updated inside transaction `tid`.
/// Recursive up to depth 32 (matching SQL Server max nesting) for multi-level cascading updates.
fn enforce_incoming_fk_on_update(
    engine: &Engine,
    session: &mut SessionState,
    tid: TxnId,
    parent_meta: &TableMeta,
    old_parent_row: &[SqlValue],
    new_parent_row: &[SqlValue],
    depth: usize,
) -> CasResult<()> {
    if depth >= 32 {
        return Err(CasError::Sql {
            number: 217,
            message: "Maximum cascading foreign key update nesting level (32) exceeded.".into(),
        });
    }
    let collation = session.collation;
    let all_tables = {
        let cat = engine.catalog.lock().unwrap();
        cat.list_tables_in_db(&parent_meta.database, None)
    };

    for child_tbl in all_tables {
        for c in &child_tbl.constraints {
            if c.is_disabled {
                continue;
            }
            if let ConstraintKind::ForeignKey {
                columns,
                ref_schema,
                ref_table,
                ref_columns,
                on_update,
                ..
            } = &c.kind
            {
                if !(ref_schema.eq_ignore_ascii_case(&parent_meta.schema)
                    && ref_table.eq_ignore_ascii_case(&parent_meta.name))
                {
                    continue;
                }
                let parent_ref_cols: Vec<String> = if ref_columns.is_empty() {
                    parent_meta
                        .columns
                        .iter()
                        .filter(|mc| mc.is_pk)
                        .map(|mc| mc.name.clone())
                        .collect()
                } else {
                    ref_columns.clone()
                };
                let parent_col_idxs: Vec<Option<usize>> = parent_ref_cols
                    .iter()
                    .map(|cn| {
                        parent_meta
                            .columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                    })
                    .collect();
                let old_parent_vals: Vec<SqlValue> = parent_col_idxs
                    .iter()
                    .map(|opt_i| {
                        opt_i
                            .and_then(|i| old_parent_row.get(i))
                            .cloned()
                            .unwrap_or(SqlValue::Null)
                    })
                    .collect();
                let new_parent_vals: Vec<SqlValue> = parent_col_idxs
                    .iter()
                    .map(|opt_i| {
                        opt_i
                            .and_then(|i| new_parent_row.get(i))
                            .cloned()
                            .unwrap_or(SqlValue::Null)
                    })
                    .collect();

                // Skip if none of the referenced parent columns actually changed value
                let key_changed = old_parent_vals
                    .iter()
                    .zip(new_parent_vals.iter())
                    .any(|(ov, nv)| !sql_value_eq_for_grouping(ov, nv, collation));
                if !key_changed {
                    continue;
                }

                let child_col_idxs: Vec<usize> = columns
                    .iter()
                    .filter_map(|cn| {
                        child_tbl
                            .columns
                            .iter()
                            .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                    })
                    .collect();

                let nfk = child_col_idxs.len().min(old_parent_vals.len());
                if nfk == 0 || old_parent_vals[..nfk].iter().any(|v| v.is_null()) {
                    continue;
                }
                if !perf_key_exists(
                    engine,
                    &child_tbl.storage_key,
                    &child_col_idxs[..nfk],
                    collation,
                    &old_parent_vals[..nfk],
                    false,
                    None,
                )? {
                    continue;
                }

                let child_rows = {
                    let cat = engine.catalog.lock().unwrap();
                    cat.storage_ref().scan_rows_with_ids(&child_tbl.storage_key)?
                };
                let referencing: Vec<(RowId, Vec<u8>, Vec<SqlValue>)> = child_rows
                    .into_iter()
                    .filter_map(|(rid, raw)| {
                        let vals: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
                        let fk_matches = child_col_idxs[..nfk]
                            .iter()
                            .zip(old_parent_vals[..nfk].iter())
                            .all(|(&ci, pv)| {
                                let cv = vals.get(ci).unwrap_or(&SqlValue::Null);
                                !cv.is_null() && sql_value_eq_for_grouping(cv, pv, collation)
                            });
                        if fk_matches {
                            Some((rid, raw, vals))
                        } else {
                            None
                        }
                    })
                    .collect();

                if referencing.is_empty() {
                    continue;
                }

                match on_update {
                    CatRefAction::NoAction => {
                        return Err(CasError::Sql {
                            number: 547,
                            message: format!(
                                "The UPDATE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in table \"{}.{}\".",
                                c.name, child_tbl.schema, child_tbl.name
                            ),
                        });
                    }
                    CatRefAction::Cascade | CatRefAction::SetNull | CatRefAction::SetDefault => {
                        for (crid, craw, mut cvals) in referencing {
                            let old_cvals = cvals.clone();
                            for (pos, &ci) in child_col_idxs[..nfk].iter().enumerate() {
                                let raw_new = match on_update {
                                    CatRefAction::Cascade => new_parent_vals[pos].clone(),
                                    CatRefAction::SetNull => SqlValue::Null,
                                    CatRefAction::SetDefault => {
                                        if let Some(ref def_sql) = child_tbl.columns[ci].default_expr {
                                            eval_sql_scalar_expr(
                                                engine,
                                                session,
                                                def_sql,
                                                &RowContext::empty(),
                                            )?
                                        } else {
                                            SqlValue::Null
                                        }
                                    }
                                    CatRefAction::NoAction => unreachable!(),
                                };
                                cvals[ci] = if raw_new.is_null() {
                                    SqlValue::Null
                                } else {
                                    let target_ty = parse_sql_type_str(&child_tbl.columns[ci].type_name);
                                    implicit_convert(&raw_new, &target_ty).unwrap_or(raw_new)
                                };
                            }
                            validate_row_constraints(engine, session, &child_tbl, &cvals, Some(crid))?;
                            update_indexed_row(engine, tid, &child_tbl.storage_key, crid, &craw, &old_cvals, &cvals)?;
                            // Recursively propagate multi-level cascading updates
                            enforce_incoming_fk_on_update(
                                engine,
                                session,
                                tid,
                                &child_tbl,
                                &old_cvals,
                                &cvals,
                                depth + 1,
                            )?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolves target table for `UPDATE` / `DELETE`, handling aliased `UPDATE t SET ... FROM tbl t JOIN ...`.
fn resolve_dml_target_table(
    engine: &Engine,
    session: &SessionState,
    target: &ObjectName,
    from: &[TableWithJoins],
) -> CasResult<(TableMeta, String)> {
    // First try direct lookup
    {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl_name) = resolve_object_with_synonym(&cat, &session.current_db, target);
        if let Some(meta) = cat.get_table_in_db(&db, &schema, &tbl_name) {
            let alias = find_alias_in_from(from, &meta.name)
                .unwrap_or_else(|| meta.name.clone());
            return Ok((meta.clone(), alias));
        }
    }

    // Otherwise check if `target` is an alias in `from`!
    if let Some(real_obj) = find_table_by_alias_in_from(from, target.name()) {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl_name) =
            resolve_object_with_synonym(&cat, &session.current_db, &real_obj);
        if let Some(meta) = cat.get_table_in_db(&db, &schema, &tbl_name) {
            return Ok((meta.clone(), target.name().to_string()));
        }
    }

    Err(CasError::Sql {
        number: 208,
        message: format!("Invalid object name '{}'.", target.full_name()),
    })
}

fn find_table_by_alias_in_from(from: &[TableWithJoins], alias_needle: &str) -> Option<ObjectName> {
    for twj in from {
        if let Some(obj) = find_table_by_alias_in_factor(&twj.relation, alias_needle) {
            return Some(obj);
        }
        for j in &twj.joins {
            if let Some(obj) = find_table_by_alias_in_factor(&j.relation, alias_needle) {
                return Some(obj);
            }
        }
    }
    None
}

fn find_table_by_alias_in_factor(tf: &TableFactor, alias_needle: &str) -> Option<ObjectName> {
    match tf {
        TableFactor::Table { name, alias, .. } => {
            if alias
                .as_ref()
                .map(|a| a.name.eq_ignore_ascii_case(alias_needle))
                .unwrap_or(false)
            {
                Some(name.clone())
            } else {
                None
            }
        }
        TableFactor::NestedJoin(inner) => find_table_by_alias_in_from(&[inner.as_ref().clone()], alias_needle),
        _ => None,
    }
}

fn find_alias_in_from(from: &[TableWithJoins], table_name: &str) -> Option<String> {
    for twj in from {
        if let TableFactor::Table { name, alias, .. } = &twj.relation {
            if name.name().eq_ignore_ascii_case(table_name) {
                return alias.as_ref().map(|a| a.name.clone());
            }
        }
        for j in &twj.joins {
            if let TableFactor::Table { name, alias, .. } = &j.relation {
                if name.name().eq_ignore_ascii_case(table_name) {
                    return alias.as_ref().map(|a| a.name.clone());
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn collect_dml_matches(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    target_alias: &str,
    all_target_rows: Vec<(RowId, Vec<u8>)>,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    ctes: &CteMap,
    limit: Option<usize>,
) -> CasResult<Vec<(RowId, Vec<u8>, Vec<SqlValue>, RowContext<'static>)>> {
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(target_alias.to_string()),
            column_name: c.name.clone(),
        })
        .collect();

    if from.is_empty() {
        let mut out = Vec::new();
        for (rid, raw) in all_target_rows {
            if let Some(lim) = limit {
                if out.len() >= lim {
                    break;
                }
            }
            let mut vals: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
            if vals.len() < meta.columns.len() {
                vals.resize(meta.columns.len(), SqlValue::Null);
            }
            let rctx = RowContext {
                columns: bindings.clone(),
                values: vals.clone(),
                outer: None,
            };
            let ok = match where_clause {
                Some(wc) => eval_bool(engine, session, wc, &rctx, ctes, None)?,
                None => true,
            };
            if ok {
                out.push((rid, raw, vals, rctx));
            }
        }
        return Ok(out);
    }

    // DML with FROM / JOIN: evaluate the FROM+WHERE join result, then match each joined row back to its target RowId
    let joined = eval_from_and_where(engine, session, from, where_clause, ctes, None)?;
    let target_col_positions: Vec<Option<usize>> = meta
        .columns
        .iter()
        .map(|mc| {
            joined
                .bindings
                .iter()
                .position(|b| {
                    b.column_name.eq_ignore_ascii_case(&mc.name)
                        && b.table_alias
                            .as_deref()
                            .map(|a| {
                                a.eq_ignore_ascii_case(target_alias)
                                    || a.eq_ignore_ascii_case(&meta.name)
                            })
                            .unwrap_or(false)
                })
                .or_else(|| {
                    joined
                        .bindings
                        .iter()
                        .position(|b| b.column_name.eq_ignore_ascii_case(&mc.name))
                })
        })
        .collect();

    let collation = session.collation;
    let decoded_targets: Vec<(RowId, Vec<u8>, Vec<SqlValue>)> = all_target_rows
        .into_iter()
        .map(|(rid, raw)| {
            let mut v: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
            if v.len() < meta.columns.len() {
                v.resize(meta.columns.len(), SqlValue::Null);
            }
            (rid, raw, v)
        })
        .collect();

    let mut matched_rids: HashSet<RowId> = HashSet::new();
    let mut out = Vec::new();
    for jrow in joined.rows {
        if let Some(lim) = limit {
            if out.len() >= lim {
                break;
            }
        }
        for (rid, raw, tvals) in &decoded_targets {
            if matched_rids.contains(rid) {
                continue;
            }
            let same_row = target_col_positions
                .iter()
                .enumerate()
                .all(|(ci, pos_opt)| match pos_opt {
                    Some(jp) => {
                        sql_value_eq_for_grouping(&tvals[ci], &jrow[*jp], collation)
                    }
                    None => true,
                });
            if same_row {
                matched_rids.insert(*rid);
                let rctx = RowContext {
                    columns: joined.bindings.clone(),
                    values: jrow.clone(),
                    outer: None,
                };
                out.push((*rid, raw.clone(), tvals.clone(), rctx));
                break;
            }
        }
    }
    Ok(out)
}

/// RT: SET ROWCOUNT n limita o DML (o menor entre TOP e ROWCOUNT).
fn rowcount_limit(session: &SessionState, top: Option<usize>) -> Option<usize> {
    match (top, session.row_limit) {
        (t, 0) => t,
        (None, r) => Some(r),
        (Some(t), r) => Some(t.min(r)),
    }
}

fn eval_top_limit(
    engine: &Engine,
    session: &mut SessionState,
    top: Option<&TopClause>,
    ctes: &CteMap,
) -> CasResult<Option<usize>> {
    let Some(t) = top else {
        return Ok(None);
    };
    let v = eval_expr(engine, session, &t.count, &RowContext::empty(), ctes, None)?;
    Ok(Some(v.to_i64()?.max(0) as usize))
}

#[allow(clippy::too_many_arguments)]
fn exec_merge(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    target: &ObjectName,
    target_alias: Option<&str>,
    source: &TableFactor,
    on: &Expr,
    clauses: &[MergeClause],
    output: Option<&OutputClause>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let cte_map = eval_dml_ctes(engine, session, ctes)?;
    let meta = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl_name) = resolve_object_with_synonym(&cat, &session.current_db, target);
        cat.get_table_in_db(&db, &schema, &tbl_name)
            .cloned()
            .ok_or_else(|| CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", target.full_name()),
            })?
    };

    let t_alias = target_alias
        .map(|s| s.to_string())
        .unwrap_or_else(|| meta.name.clone());
    let src_twj = TableWithJoins {
        relation: source.clone(),
        joins: Vec::new(),
    };
    let src_rel = eval_from_and_where(engine, session, &[src_twj], None, &cte_map, None)?;

    let t_bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(t_alias.clone()),
            column_name: c.name.clone(),
        })
        .collect();

    let (inserted_out, deleted_out, total_affected) = with_dml_txn(engine, session, |tid, sess| {
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        lm.acquire(
            tid,
            LockResource::Table(meta.storage_key.clone()),
            LockMode::Exclusive,
            cassql_core::det::lock_timeout_ms(5000),
        )?;

        let existing_rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };
        let target_rows: Vec<(RowId, Vec<u8>, Vec<SqlValue>)> = existing_rows
            .into_iter()
            .map(|(rid, raw)| {
                let mut v: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
                if v.len() < meta.columns.len() {
                    v.resize(meta.columns.len(), SqlValue::Null);
                }
                (rid, raw, v)
            })
            .collect();

        let mut combined_bindings = t_bindings.clone();
        combined_bindings.extend(src_rel.bindings.clone());

        let mut target_matched = vec![false; target_rows.len()];
        let mut ins_rows: Vec<Vec<SqlValue>> = Vec::new();
        let mut del_rows: Vec<Vec<SqlValue>> = Vec::new();
        let mut actions: Vec<&'static str> = Vec::new();
        let mut affected = 0usize;

        let sk = &meta.storage_key;
        let apply_action = |sess: &mut SessionState,
                            action: &MergeMatchedAction,
                            rid: RowId,
                            old_bytes: &[u8],
                            tvals: &[SqlValue],
                            ctx: &RowContext<'_>|
         -> CasResult<(&'static str, Vec<SqlValue>)> {
            match action {
                MergeMatchedAction::Update(assigns) => {
                    let new_vals = apply_update_assignments(engine, sess, &meta, tvals, ctx, assigns, &cte_map)?;
                    validate_row_constraints(engine, sess, &meta, &new_vals, Some(rid))?;
                    update_indexed_row(engine, tid, sk, rid, old_bytes, tvals, &new_vals)?;
                    enforce_incoming_fk_on_update(engine, sess, tid, &meta, tvals, &new_vals, 0)?;
                    Ok(("UPDATE", new_vals))
                }
                MergeMatchedAction::Delete => {
                    enforce_incoming_fk_on_delete(engine, sess, tid, &meta, tvals)?;
                    let mut cat = engine.catalog.lock().unwrap();
                    if !cat.storage().delete_row(sk, rid)? {
                        return Err(CasError::NotFound(format!("row {:?}", rid)));
                    }
                    engine.txn.lock().unwrap().record_undo(
                        tid,
                        UndoEntry::Delete {
                            table: sk.clone(),
                            page_id: rid.page_id,
                            slot_id: rid.slot_id,
                            old_row: old_bytes.to_vec(),
                        },
                    )?;
                    cat.storage().maintain_indexes_on_delete(sk, tvals, rid)?;
                    engine.wal.lock().unwrap().append(
                        tid.0,
                        WalRecordType::Delete {
                            table: sk.clone(),
                            page_id: rid.page_id,
                            slot_id: rid.slot_id,
                            before: old_bytes.to_vec(),
                        },
                    )?;
                    Ok(("DELETE", vec![SqlValue::Null; meta.columns.len()]))
                }
            }
        };

        for srow in &src_rel.rows {
            let mut src_matched_any = false;
            for (ti, (rid, old_bytes, tvals)) in target_rows.iter().enumerate() {
                let mut combined_vals = tvals.clone();
                combined_vals.extend_from_slice(srow);
                let rctx = RowContext {
                    columns: combined_bindings.clone(),
                    values: combined_vals,
                    outer: None,
                };
                if !eval_bool(engine, sess, on, &rctx, &cte_map, None)? {
                    continue;
                }
                src_matched_any = true;
                target_matched[ti] = true;

                // Find first matching WHEN MATCHED clause
                for cl in clauses {
                    if let MergeClause::Matched { condition, action } = cl {
                        let cond_ok = match condition {
                            Some(c) => eval_bool(engine, sess, c, &rctx, &cte_map, None)?,
                            None => true,
                        };
                        if !cond_ok {
                            continue;
                        }
                        let (name, values) = apply_action(sess, action, *rid, old_bytes, tvals, &rctx)?;
                        del_rows.push(tvals.clone());
                        ins_rows.push(values);
                        actions.push(name);
                        affected += 1;
                        break;
                    }
                }
            }

            if !src_matched_any {
                let sctx = RowContext {
                    columns: src_rel.bindings.clone(),
                    values: srow.clone(),
                    outer: None,
                };
                for cl in clauses {
                    if let MergeClause::NotMatchedByTarget {
                        condition,
                        columns,
                        values,
                        default_values,
                    } = cl
                    {
                        let cond_ok = match condition {
                            Some(c) => eval_bool(engine, sess, c, &sctx, &cte_map, None)?,
                            None => true,
                        };
                        if !cond_ok {
                            continue;
                        }
                        let eval_vals: Vec<Option<SqlValue>> = if *default_values {
                            Vec::new()
                        } else {
                            let mut vs = Vec::with_capacity(values.len());
                            for ve in values {
                                if matches!(ve, Expr::Default) {
                                    vs.push(None);
                                } else {
                                    vs.push(Some(eval_expr(
                                        engine, sess, ve, &sctx, &cte_map, None,
                                    )?));
                                }
                            }
                            vs
                        };
                        let built =
                            build_row_for_insert(engine, sess, &meta, columns, &eval_vals, false)?;
                        validate_row_constraints(engine, sess, &meta, &built, None)?;
                        let row_bytes = serde_json::to_vec(&built)?;
                        {
                            let mut cat = engine.catalog.lock().unwrap();
                            let rid = cat.storage().insert_row_returning_id(sk, row_bytes.clone())?;
                            engine.txn.lock().unwrap().record_undo(
                                tid,
                                UndoEntry::Insert {
                                    table: sk.clone(),
                                    page_id: rid.page_id,
                                    slot_id: rid.slot_id,
                                },
                            )?;
                            cat.storage().maintain_indexes_on_insert(sk, &built, rid)?;
                            engine.wal.lock().unwrap().append(
                                tid.0,
                                WalRecordType::Insert { table: sk.clone(), data: row_bytes },
                            )?;
                        }
                        ins_rows.push(built);
                        del_rows.push(vec![SqlValue::Null; meta.columns.len()]);
                        actions.push("INSERT");
                        affected += 1;
                        break;
                    }
                }
            }
        }

        // WHEN NOT MATCHED BY SOURCE
        for (ti, (rid, old_bytes, tvals)) in target_rows.iter().enumerate() {
            if target_matched[ti] {
                continue;
            }
            let tctx = RowContext {
                columns: t_bindings.clone(),
                values: tvals.clone(),
                outer: None,
            };
            for cl in clauses {
                if let MergeClause::NotMatchedBySource { condition, action } = cl {
                    let cond_ok = match condition {
                        Some(c) => eval_bool(engine, sess, c, &tctx, &cte_map, None)?,
                        None => true,
                    };
                    if !cond_ok {
                        continue;
                    }
                    let (name, values) = apply_action(sess, action, *rid, old_bytes, tvals, &tctx)?;
                    del_rows.push(tvals.clone());
                    ins_rows.push(values);
                    actions.push(name);
                    affected += 1;
                    break;
                }
            }
        }

        if let Some(oc) = output {
            emit_output_clause_ex(engine, sess, oc, &meta, &ins_rows, &del_rows, Some(&actions), out)?;
        }
        Ok((ins_rows, del_rows, affected))
    })?;

    session.last_rowcount = total_affected as i64;
    let _ = (&inserted_out, &deleted_out);
    out.rows_affected += total_affected;
    out.push_count(session, total_affected);
    out.message = format!("{} row(s) merged.", total_affected);
    Ok(())
}

fn exec_truncate(
    engine: &Engine,
    session: &mut SessionState,
    table: &ObjectName,
    out: &mut ExecResult,
) -> CasResult<()> {
    let raw_name = table.name();
    if table.parts.len() == 1 && raw_name.starts_with('#') {
        let key = raw_name.to_ascii_lowercase();
        if let Some((_, rows)) = session.temp_tables.get_mut(&key) {
            rows.clear();
            out.message = format!("Table '{}' truncated.", raw_name);
            return Ok(());
        }
        return Err(CasError::Sql {
            number: 208,
            message: format!("Invalid object name '{}'.", raw_name),
        });
    }

    let cat = engine.catalog.lock().unwrap();
    let (db, schema, tbl_name) = resolve_object_with_synonym(&cat, &session.current_db, table);
    let meta = cat
        .get_table_in_db(&db, &schema, &tbl_name)
        .cloned()
        .ok_or_else(|| CasError::Sql {
            number: 208,
            message: format!("Invalid object name '{}'.", table.full_name()),
        })?;

    // Disallow TRUNCATE if referenced by a FOREIGN KEY (SQL Server error 4712)
    for other in cat.list_tables_in_db(&db, None) {
        for c in &other.constraints {
            if let ConstraintKind::ForeignKey {
                ref_schema,
                ref_table,
                ..
            } = &c.kind
            {
                if ref_schema.eq_ignore_ascii_case(&meta.schema)
                    && ref_table.eq_ignore_ascii_case(&meta.name)
                {
                    return Err(CasError::Sql {
                        number: 4712,
                        message: format!(
                            "Cannot truncate table '{}.{}' because it is being referenced by a FOREIGN KEY constraint.",
                            meta.schema, meta.name
                        ),
                    });
                }
            }
        }
    }

    drop(cat);
    // RT: TRUNCATE passa pelo undo/WAL (linha a linha) para ser desfeito por ROLLBACK.
    // ponytail: custo O(linhas) em vez de desalocar paginas; otimizar com log de desalocacao se ficar lento.
    let in_explicit_txn = session.current_txn.is_some();
    with_dml_txn(engine, session, |tid, _sess| {
        let rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };
        for (rid, old_bytes) in rows {
            let old_vals: Vec<SqlValue> = serde_json::from_slice(&old_bytes).unwrap_or_default();
            {
                let mut cat = engine.catalog.lock().unwrap();
                let _ = cat
                    .storage()
                    .maintain_indexes_on_delete(&meta.storage_key, &old_vals, rid);
                cat.storage().delete_row(&meta.storage_key, rid)?;
            }
            engine.wal.lock().unwrap().append(
                tid.0,
                WalRecordType::Delete {
                    table: meta.storage_key.clone(),
                    page_id: rid.page_id,
                    slot_id: rid.slot_id,
                    before: old_bytes.clone(),
                },
            )?;
            engine.txn.lock().unwrap().record_undo(
                tid,
                UndoEntry::Delete {
                    table: meta.storage_key.clone(),
                    page_id: rid.page_id,
                    slot_id: rid.slot_id,
                    old_row: old_bytes,
                },
            )?;
        }
        Ok(())
    })?;
    // Reset IDENTITY column back to seed (next insert will generate seed!).
    // ponytail: dentro de BEGIN TRAN o contador nao e revertido por ROLLBACK, entao nao reiniciamos nesse caso.
    if !in_explicit_txn {
        if let Some(id_col) = meta.columns.iter().find(|c| c.is_identity) {
            let reset_val = id_col.identity_seed - id_col.identity_increment;
            let mut cat = engine.catalog.lock().unwrap();
            let _ = cat.reseed_identity(&db, &schema, &tbl_name, reset_val);
        }
    }

    out.message = format!("Table '{}.{}' truncated.", meta.schema, meta.name);
    Ok(())
}

fn emit_output_clause(
    engine: &Engine,
    session: &mut SessionState,
    output: &OutputClause,
    meta: &TableMeta,
    inserted: &[Vec<SqlValue>],
    deleted: &[Vec<SqlValue>],
    out: &mut ExecResult,
) -> CasResult<()> {
    emit_output_clause_ex(engine, session, output, meta, inserted, deleted, None, out)
}

/// RT: `actions` (MERGE) expoe `$action` como pseudo-coluna ('INSERT'/'UPDATE'/'DELETE').
#[allow(clippy::too_many_arguments)]
fn emit_output_clause_ex(
    engine: &Engine,
    session: &mut SessionState,
    output: &OutputClause,
    meta: &TableMeta,
    inserted: &[Vec<SqlValue>],
    deleted: &[Vec<SqlValue>],
    actions: Option<&[&str]>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let n = inserted.len().max(deleted.len());
    if n == 0 {
        return Ok(());
    }

    let mut bindings = Vec::new();
    let mut col_types = Vec::new();
    for c in &meta.columns {
        bindings.push(ColumnBinding {
            table_alias: Some("inserted".into()),
            column_name: c.name.clone(),
        });
        col_types.push(TypedColumn {
            name: c.name.clone(),
            sql_type: parse_sql_type_str(&c.type_name),
            nullable: c.nullable,
        });
    }
    for c in &meta.columns {
        bindings.push(ColumnBinding {
            table_alias: Some("deleted".into()),
            column_name: c.name.clone(),
        });
        col_types.push(TypedColumn {
            name: c.name.clone(),
            sql_type: parse_sql_type_str(&c.type_name),
            nullable: c.nullable,
        });
    }

    let mut out_cols: Vec<TypedColumn> = Vec::new();
    enum OutSpec {
        Direct(usize),
        Expr(Expr),
    }
    let mut specs = Vec::new();

    for item in &output.items {
        match item {
            SelectItem::Wildcard => {
                for (i, tc) in col_types[..meta.columns.len()].iter().enumerate() {
                    out_cols.push(tc.clone());
                    specs.push(OutSpec::Direct(i));
                }
            }
            SelectItem::QualifiedWildcard(parts) => {
                let prefix = parts.last().map(|s| s.as_str()).unwrap_or("");
                let offset = if prefix.eq_ignore_ascii_case("deleted") {
                    meta.columns.len()
                } else {
                    0
                };
                for i in 0..meta.columns.len() {
                    out_cols.push(col_types[offset + i].clone());
                    specs.push(OutSpec::Direct(offset + i));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    Expr::Identifier(s) => s.clone(),
                    Expr::CompoundIdentifier(p) => p.last().cloned().unwrap_or_default(),
                    _ => String::new(),
                });
                out_cols.push(TypedColumn {
                    name,
                    sql_type: SqlType::NVarChar { max: None },
                    nullable: true,
                });
                specs.push(OutSpec::Expr(expr.clone()));
            }
            _ => {}
        }
    }

    let empty_ctes = CteMap::new();
    let mut out_rows = Vec::with_capacity(n);
    for i in 0..n {
        let mut vals = inserted
            .get(i)
            .cloned()
            .unwrap_or_else(|| vec![SqlValue::Null; meta.columns.len()]);
        vals.extend(
            deleted
                .get(i)
                .cloned()
                .unwrap_or_else(|| vec![SqlValue::Null; meta.columns.len()]),
        );
        let rctx = RowContext {
            columns: bindings.clone(),
            values: vals.clone(),
            outer: None,
        };
        let mut proj = Vec::with_capacity(specs.len());
        for sp in &specs {
            let v = match sp {
                OutSpec::Direct(idx) => vals.get(*idx).cloned().unwrap_or(SqlValue::Null),
                OutSpec::Expr(Expr::Identifier(s)) if s.eq_ignore_ascii_case("$action") => {
                    SqlValue::String(
                        actions
                            .and_then(|a| a.get(i))
                            .copied()
                            .unwrap_or("")
                            .to_string(),
                    )
                }
                OutSpec::Expr(e) => eval_expr(engine, session, e, &rctx, &empty_ctes, None)?,
            };
            proj.push(v);
        }
        out_rows.push(proj);
    }

    // Refine column types from runtime values (widened so TDS max_len accommodates all rows)
    for (ci, tc) in out_cols.iter_mut().enumerate() {
        tc.sql_type = query::infer_column_type_from_rows(&out_rows, ci, tc.sql_type.clone());
    }

    if let Some(ref into_tbl) = output.into_table {
        // Linhas do OUTPUT no destino pelas colunas de `INTO t (c1, c2)` (ou todas, na ordem), convertidas ao tipo de cada coluna
        // como num INSERT (245, 2628). Antes iam por posição e sem conversão: `OUTPUT inserted.id INTO log(s)` gravava número em
        // `varchar`, e `'abcdef'` entrava em `varchar(3)` (NEO4B r18).
        let to_dest = |dm: &TableMeta, rows: Vec<Vec<SqlValue>>| -> CasResult<Vec<Vec<SqlValue>>> {
            let idx: Vec<usize> = if output.into_columns.is_empty() {
                (0..dm.columns.len()).collect()
            } else {
                output
                    .into_columns
                    .iter()
                    .map(|c| {
                        dm.columns.iter().position(|m| m.name.eq_ignore_ascii_case(c)).ok_or_else(|| CasError::Sql {
                            number: 207,
                            message: format!("Invalid column name '{}'.", c),
                        })
                    })
                    .collect::<CasResult<_>>()?
            };
            if rows.first().is_some_and(|r| r.len() != idx.len()) {
                return Err(CasError::Sql {
                    number: 404,
                    message: "The column reference \"inserted\" or \"deleted\" in the OUTPUT INTO clause does not match the number of columns of the target table.".into(),
                });
            }
            rows.into_iter()
                .map(|r| {
                    let mut full = vec![SqlValue::Null; dm.columns.len()];
                    for (v, &i) in r.into_iter().zip(&idx) {
                        let ty = parse_sql_type_str(&dm.columns[i].type_name);
                        if !v.is_null() {
                            check_truncation(dm, &dm.columns[i].name, &v, &ty)?;
                            full[i] = implicit_convert(&v, &ty)?;
                        }
                    }
                    Ok(full)
                })
                .collect()
        };
        let raw = into_tbl.name();
        if into_tbl.parts.len() == 1 && (raw.starts_with('#') || raw.starts_with('@')) {
            let tkey = raw.to_ascii_lowercase();
            if let Some((dm, _)) = session.temp_tables.get(&tkey) {
                let conv = to_dest(dm, out_rows)?;
                session.temp_tables.get_mut(&tkey).unwrap().1.extend(conv);
            }
        } else {
            let cat_meta = {
                let cat = engine.catalog.lock().unwrap();
                let (db, schema, name) =
                    resolve_object_with_synonym(&cat, &session.current_db, into_tbl);
                cat.get_table_in_db(&db, &schema, &name).cloned()
            };
            if let Some(cm) = cat_meta {
                let out_rows = to_dest(&cm, out_rows)?;
                let mut cat = engine.catalog.lock().unwrap();
                for r in out_rows {
                    let bytes = serde_json::to_vec(&r)?;
                    cat.storage().insert_row_returning_id(&cm.storage_key, bytes)?;
                }
                cat.storage().commit_flush()?; // PERF: um flush por lote (antes: por linha)
            }
        }
    } else {
        out.push_result_set(ResultSet {
            columns: out_cols,
            rows: out_rows,
        });
    }

    Ok(())
}

/// RT: o login da sessao e sysadmin (ou `sa`).
fn session_is_sysadmin(engine: &Engine, session: &SessionState) -> bool {
    engine
        .auth
        .get_login(&session.login_name)
        .map(|i| i.server_roles.iter().any(|r| r.eq_ignore_ascii_case("sysadmin")))
        .unwrap_or_else(|| session.login_name.eq_ignore_ascii_case("sa"))
}

fn session_allowed_restricted_user(engine: &Engine, session: &SessionState, db: &str) -> bool {
    if session_is_sysadmin(engine, session) {
        return true;
    }
    if let Some(info) = engine.auth.get_login(&session.login_name) {
        if info
            .server_roles
            .iter()
            .any(|r| r.eq_ignore_ascii_case("dbcreator"))
        {
            return true;
        }
    }
    let c = engine.auth.caller(session.session_id, &session.login_name);
    engine.auth.is_dbo(&c, db)
        || (c.as_user.is_none()
            && engine
                .auth
                .database_owner(db)
                .eq_ignore_ascii_case(&c.login))
}

/// RT: porta unica de "o banco pode ser aberto por esta sessao?".
/// `entering` = true para USE/login (valida SINGLE_USER/RESTRICTED_USER); false para uso corrente do banco
/// (so estado). Estado vem do catalogo (`DatabaseState`, `user_access`).
/// RESTRICTED_USER libera sysadmin, dbcreator e db_owner/dbo do banco; demais recebem erro 18456 (state 38).
pub(crate) fn check_database_open(
    engine: &Engine,
    session: &SessionState,
    db: &str,
    entering: bool,
) -> CasResult<()> {
    let (name, state, user_access) = {
        let cat = engine.catalog.lock().unwrap();
        match cat.get_database(db) {
            Some(d) => (d.name.clone(), d.state, d.user_access.clone()),
            None => return Ok(()), // inexistente: quem chama decide (911)
        }
    };
    let (number, message) = match state {
        DatabaseState::Online => (0, String::new()),
        DatabaseState::Restoring => (
            927,
            format!("Database '{}' cannot be opened. It is in the middle of a restore.", name),
        ),
        DatabaseState::Offline => (
            942,
            format!("Database '{}' cannot be opened because it is offline.", name),
        ),
        DatabaseState::Suspect => (
            926,
            format!(
                "Database '{}' cannot be opened. It has been marked SUSPECT by recovery. See the SQL Server errorlog for more information.",
                name
            ),
        ),
        DatabaseState::Recovering => (
            921,
            format!("Database '{}' has not been recovered yet. Wait and try the query again.", name),
        ),
        DatabaseState::RecoveryPending => (
            945,
            format!(
                "Database '{}' cannot be opened because some of the database files are inaccessible or the database is in the RECOVERY PENDING state.",
                name
            ),
        ),
        DatabaseState::Emergency => (0, String::new()),
    };
    if number != 0 {
        return Err(CasError::Sql { number, message });
    }
    if !entering || session.current_db.eq_ignore_ascii_case(&name) {
        return Ok(());
    }
    let ua = {
        let admin_ua = engine.admin.lock().unwrap().db_access(&name).user_access;
        if user_access.eq_ignore_ascii_case("MULTI_USER") { admin_ua } else { user_access }
    };
    if ua.eq_ignore_ascii_case("SINGLE_USER") {
        let me = session.session_id as i32;
        let busy = engine
            .diag
            .list_sessions()
            .iter()
            .any(|s| s.session_id != me && s.database_name.eq_ignore_ascii_case(&name));
        if busy {
            return Err(CasError::Sql {
                number: 924,
                message: format!(
                    "Database '{}' is already open and can only have one user at a time.",
                    name
                ),
            });
        }
    } else if ua.eq_ignore_ascii_case("RESTRICTED_USER")
        && !session_allowed_restricted_user(engine, session, &name)
    {
        return Err(CasError::Sql {
            number: 18456,
            message: format!(
                "Login failed for user '{}'. Reason: Failed to open the explicitly specified database '{}' because it is in RESTRICTED_USER mode.",
                session.login_name, name
            ),
        });
    }
    Ok(())
}

/// RT: DML sobre view. Devolve Ok(true) se tratou (INSTEAD OF ou reescrita para a tabela base).
/// ponytail: reescrita so para view de UMA tabela sem DISTINCT/GROUP BY/TOP/JOIN; colunas com alias
/// sao mapeadas em INSERT/SET, mas o WHERE do usuario nao e remapeado (use os nomes da tabela base).
fn exec_view_dml(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    out: &mut ExecResult,
) -> CasResult<bool> {
    let target = match stmt {
        Statement::Insert { table, .. } => table,
        Statement::Update { target, .. } => target,
        Statement::Delete { target, .. } => target,
        _ => return Ok(false),
    };
    let raw = target.name();
    if raw.starts_with('#') || raw.starts_with('@') {
        return Ok(false);
    }
    let (db, schema, vname, vdef) = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, target);
        if cat.get_table_in_db(&db, &schema, &name).is_some() {
            return Ok(false);
        }
        match cat.get_view_in_db(&db, &schema, &name) {
            Some(v) => (db, schema, v.name.clone(), v.definition_sql.clone()),
            None => return Ok(false),
        }
    };
    let event = match stmt {
        Statement::Insert { .. } => CatTriggerEvent::Insert,
        Statement::Update { .. } => CatTriggerEvent::Update,
        _ => CatTriggerEvent::Delete,
    };
    // Colunas da view (nomes/tipos) executando SELECT * FROM view.
    let sel_all = parse_sql(&format!("SELECT * FROM [{}].[{}]", schema, vname))?;
    let Some(Statement::Query(mut vq)) = sel_all.into_iter().next() else {
        return Ok(false);
    };
    let probe = match execute_query_top(engine, session, &vq, &CteMap::new())? {
        QueryExecOutcome::ResultSet(rs) => rs,
        _ => return Ok(false),
    };
    let view_cols: Vec<ColumnMeta> = probe
        .columns
        .iter()
        .map(|c| ColumnMeta::new(c.name.clone(), data_type_name(&c.sql_type), true, false))
        .collect();
    let view_meta = TableMeta {
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: vname.clone(),
        columns: view_cols,
        constraints: Vec::new(),
        indexes: Vec::new(),
        storage_key: String::new(),
        created_at_ms: 0,
        modified_at_ms: 0,
        partition_map: None,
    };

    if has_triggers(engine, &view_meta, event, CatTriggerTiming::InsteadOf) {
        let cte_empty = CteMap::new();
        let (ins, del, cnt) = match stmt {
            Statement::Insert { columns, source, .. } => {
                let InsertSource::Values(rows) = source else {
                    return Err(CasError::Sql {
                        number: 4406,
                        message: "INSERT into a view with INSTEAD OF trigger supports only VALUES.".into(),
                    });
                };
                let names: Vec<String> = if columns.is_empty() {
                    view_meta.columns.iter().map(|c| c.name.clone()).collect()
                } else {
                    columns.clone()
                };
                let mut out_rows = Vec::new();
                for erow in rows {
                    let mut row = vec![SqlValue::Null; view_meta.columns.len()];
                    for (n, e) in names.iter().zip(erow) {
                        if let Some(i) = view_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n)) {
                            if !matches!(e, Expr::Default) {
                                row[i] = eval_expr(engine, session, e, &RowContext::empty(), &cte_empty, None)?;
                            }
                        }
                    }
                    out_rows.push(row);
                }
                let n = out_rows.len();
                (out_rows, Vec::new(), n)
            }
            Statement::Update { assignments, where_clause, .. } => {
                if let SetExpr::Select(s) = &mut vq.body {
                    s.where_clause = where_clause.clone();
                }
                let rs = match execute_query_top(engine, session, &vq, &CteMap::new())? {
                    QueryExecOutcome::ResultSet(rs) => rs,
                    _ => ResultSet::default(),
                };
                let bindings: Vec<ColumnBinding> = view_meta
                    .columns
                    .iter()
                    .map(|c| ColumnBinding { table_alias: Some(vname.clone()), column_name: c.name.clone() })
                    .collect();
                let mut news = Vec::new();
                for old in &rs.rows {
                    let rctx = RowContext { columns: bindings.clone(), values: old.clone(), outer: None };
                    news.push(apply_update_assignments(
                        engine, session, &view_meta, old, &rctx, assignments, &cte_empty,
                    )?);
                }
                let n = news.len();
                (news, rs.rows, n)
            }
            Statement::Delete { where_clause, .. } => {
                if let SetExpr::Select(s) = &mut vq.body {
                    s.where_clause = where_clause.clone();
                }
                let rs = match execute_query_top(engine, session, &vq, &CteMap::new())? {
                    QueryExecOutcome::ResultSet(rs) => rs,
                    _ => ResultSet::default(),
                };
                let n = rs.rows.len();
                (Vec::new(), rs.rows, n)
            }
            _ => return Ok(false),
        };
        with_dml_txn(engine, session, |_tid, sess| {
            fire_triggers(engine, sess, &view_meta, event, CatTriggerTiming::InsteadOf, &ins, &del, out)
        })?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) affected.", cnt);
        return Ok(true);
    }

    // View simples: reescreve para a tabela base.
    let parsed = parse_sql(&vdef)?;
    let Some(Statement::Query(q)) = parsed.into_iter().next() else {
        return Ok(false);
    };
    let SetExpr::Select(sel) = &q.body else {
        return Ok(false);
    };
    let simple = !sel.distinct
        && sel.top.is_none()
        && sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.from.len() == 1
        && sel.from[0].joins.is_empty()
        && q.ctes.is_empty();
    let TableFactor::Table { name: base, .. } = &sel.from[0].relation else {
        return Err(not_updatable(&vname));
    };
    if !simple {
        return Err(not_updatable(&vname));
    }
    // nome da coluna na view -> nome na tabela base
    let mut map: Vec<(String, String)> = Vec::new();
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => {}
            SelectItem::Expr { expr, alias } => {
                let b = match expr {
                    Expr::Identifier(s) => s.clone(),
                    Expr::CompoundIdentifier(p) => p.last().cloned().unwrap_or_default(),
                    _ => return Err(not_updatable(&vname)),
                };
                map.push((alias.clone().unwrap_or_else(|| b.clone()), b));
            }
            _ => return Err(not_updatable(&vname)),
        }
    }
    let to_base = |n: &str| -> String {
        map.iter()
            .find(|(v, _)| v.eq_ignore_ascii_case(n))
            .map(|(_, b)| b.clone())
            .unwrap_or_else(|| n.to_string())
    };
    let view_where = sel.where_clause.clone();
    let and = |a: Option<Expr>, b: Option<&Expr>| -> Option<Expr> {
        match (a, b) {
            (Some(x), Some(y)) => Some(Expr::Binary {
                left: Box::new(x),
                op: cassql_sql_parser::BinOp::And,
                right: Box::new(y.clone()),
            }),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y.clone()),
            (None, None) => None,
        }
    };
    let check_wh = if vdef.contains(VIEW_CHECK_MARK)
        && matches!(stmt, Statement::Insert { .. } | Statement::Update { .. })
    {
        view_where.clone()
    } else {
        None
    };
    let run = |session: &mut SessionState, out: &mut ExecResult| -> CasResult<bool> {
    match stmt {
        Statement::Insert { ctes, columns, output, source, .. } => {
            let cols: Vec<String> = if columns.is_empty() {
                probe.columns.iter().map(|c| to_base(&c.name)).collect()
            } else {
                columns.iter().map(|c| to_base(c)).collect()
            };
            exec_insert(engine, session, ctes, base, &cols, output.as_ref(), source, out)?;
        }
        Statement::Update { ctes, top, assignments, output, from, where_clause, .. } => {
            let assigns: Vec<Assignment> = assignments
                .iter()
                .map(|a| Assignment {
                    target: ObjectName::single(to_base(a.target.name())),
                    op: a.op,
                    value: a.value.clone(),
                })
                .collect();
            let wh = and(view_where, where_clause.as_ref());
            exec_update(
                engine, session, ctes, top.as_ref(), base, &assigns, output.as_ref(), from, wh.as_ref(), out,
            )?;
        }
        Statement::Delete { ctes, top, output, from, where_clause, .. } => {
            let wh = and(view_where, where_clause.as_ref());
            exec_delete(engine, session, ctes, top.as_ref(), base, output.as_ref(), from, wh.as_ref(), out)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
    };
    if let Some(vw) = check_wh {
        let base_obj = base.clone();
        with_dml_txn(engine, session, |tid, sess| {
            let mark = engine.txn.lock().unwrap().undo_mark(tid);
            run(sess, out)?;
            check_view_option(engine, tid, mark, &base_obj, &vw, &vname)
        })?;
        Ok(true)
    } else {
        run(session, out)
    }
}

/// RT2: WITH CHECK OPTION: cada linha gravada pelo DML (Insert/Update do undo log desde `mark`) deve
/// satisfazer o WHERE da view; senao erro 550 e o statement inteiro e desfeito.
fn check_view_option(
    engine: &Engine,
    tid: TxnId,
    mark: usize,
    base: &ObjectName,
    view_where: &Expr,
    view: &str,
) -> CasResult<()> {
    let written: Vec<UndoEntry> = engine.txn.lock().unwrap().undo_since(tid, mark);
    if written.is_empty() {
        return Ok(());
    }
    let (meta, rows): (TableMeta, Vec<(RowId, Vec<u8>)>) = {
        let cat = engine.catalog.lock().unwrap();
        let db = base.database().unwrap_or(cat.current_database()).to_string();
        let schema = base.schema().unwrap_or("dbo");
        let Some(m) = cat.get_table_in_db(&db, schema, base.name()).cloned() else {
            return Ok(());
        };
        let rows = cat.storage_ref().scan_rows_with_ids(&m.storage_key).unwrap_or_default();
        (m, rows)
    };
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding { table_alias: Some(meta.name.clone()), column_name: c.name.clone() })
        .collect();
    let mut tmp = SessionState::new(0);
    for e in written {
        let (UndoEntry::Insert { table, page_id, slot_id }
        | UndoEntry::Update { table, page_id, slot_id, .. }) = e
        else {
            continue;
        };
        if table != meta.storage_key {
            continue;
        }
        let Some((_, raw)) = rows.iter().find(|(r, _)| r.page_id == page_id && r.slot_id == slot_id) else {
            continue;
        };
        let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(raw) else {
            continue;
        };
        let ctx = RowContext { columns: bindings.clone(), values: vals, outer: None };
        if !eval_bool(engine, &mut tmp, view_where, &ctx, &CteMap::new(), None)? {
            return Err(CasError::Sql {
                number: 550,
                message: format!(
                    "The attempted insert or update failed because the target view either specifies WITH CHECK OPTION or spans a view that specifies WITH CHECK OPTION and one or more rows resulting from the operation did not qualify under the CHECK OPTION constraint. (view '{}')",
                    view
                ),
            });
        }
    }
    Ok(())
}

/// `WITH c AS (SELECT .. FROM t WHERE ..) UPDATE/DELETE c ...`: reescreve para a tabela base com o WHERE da CTE, como a view
/// simples. Antes `UPDATE c` dava 208 e, com a CTE de mesmo nome da tabela, a CTE era ignorada e a tabela inteira mudava (NEO4B r18).
/// ponytail: como em `exec_view_dml`, o WHERE do usuário não é remapeado (use os nomes da tabela base); CTE com join, TOP, DISTINCT
/// ou GROUP BY dá 4405.
fn rewrite_cte_dml(stmt: &Statement) -> CasResult<Option<Statement>> {
    let (ctes, target, from) = match stmt {
        Statement::Update { ctes, target, from, .. } | Statement::Delete { ctes, target, from, .. } => (ctes, target, from),
        _ => return Ok(None),
    };
    if target.parts.len() != 1 || !from.is_empty() {
        return Ok(None);
    }
    let Some(pos) = ctes.iter().position(|c| c.name.eq_ignore_ascii_case(target.name())) else {
        return Ok(None);
    };
    let cte = &ctes[pos];
    let SetExpr::Select(sel) = &cte.query.body else {
        return Err(not_updatable(&cte.name));
    };
    let simple = cte.query.ctes.is_empty()
        && !sel.distinct
        && sel.top.is_none()
        && sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.from.len() == 1
        && sel.from[0].joins.is_empty();
    let base = match (&sel.from.first().map(|f| &f.relation), simple) {
        (Some(TableFactor::Table { name, .. }), true) => name.clone(),
        _ => return Err(not_updatable(&cte.name)),
    };
    if base.parts.len() == 1 && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(base.name())) {
        if base.name().eq_ignore_ascii_case(&cte.name) {
            return Err(CasError::Sql {
                number: 252,
                message: format!(
                    "Recursive common table expression '{}' does not contain a top-level UNION ALL operator.",
                    cte.name
                ),
            });
        }
        return Err(not_updatable(&cte.name));
    }
    // nome na CTE -> nome na tabela base (lista de colunas da CTE, ou apelido da projeção)
    let mut map: Vec<(String, String)> = Vec::new();
    for (i, item) in sel.projection.iter().enumerate() {
        match item {
            SelectItem::Wildcard if cte.columns.is_empty() => {}
            SelectItem::Expr { expr: Expr::Identifier(b), alias } => {
                map.push((cte.columns.get(i).or(alias.as_ref()).unwrap_or(b).clone(), b.clone()))
            }
            SelectItem::Expr { expr: Expr::CompoundIdentifier(p), alias } => {
                let b = p.last().cloned().unwrap_or_default();
                map.push((cte.columns.get(i).or(alias.as_ref()).cloned().unwrap_or_else(|| b.clone()), b))
            }
            _ => return Err(not_updatable(&cte.name)),
        }
    }
    let to_base = |n: &str| {
        map.iter().find(|(v, _)| v.eq_ignore_ascii_case(n)).map(|(_, b)| b.clone()).unwrap_or_else(|| n.to_string())
    };
    let and = |a: Option<Expr>, b: &Option<Expr>| match (a, b) {
        (Some(x), Some(y)) => Some(Expr::Binary {
            left: Box::new(x),
            op: cassql_sql_parser::BinOp::And,
            right: Box::new(y.clone()),
        }),
        (x, y) => x.or_else(|| y.clone()),
    };
    let mut rest = ctes.clone();
    rest.remove(pos);
    Ok(Some(match stmt {
        Statement::Update { top, assignments, output, where_clause, .. } => Statement::Update {
            ctes: rest,
            top: top.clone(),
            target: base,
            assignments: assignments
                .iter()
                .map(|a| Assignment {
                    target: if a.target.name().starts_with('@') {
                        a.target.clone()
                    } else {
                        ObjectName::single(to_base(a.target.name()))
                    },
                    op: a.op,
                    value: a.value.clone(),
                })
                .collect(),
            output: output.clone(),
            from: Vec::new(),
            where_clause: and(sel.where_clause.clone(), where_clause),
        },
        Statement::Delete { top, output, where_clause, .. } => Statement::Delete {
            ctes: rest,
            top: top.clone(),
            target: base,
            output: output.clone(),
            from: Vec::new(),
            where_clause: and(sel.where_clause.clone(), where_clause),
        },
        _ => return Ok(None),
    }))
}

fn not_updatable(view: &str) -> CasError {
    CasError::Sql {
        number: 4405,
        message: format!(
            "View or function '{}' is not updatable because the modification affects multiple base tables.",
            view
        ),
    }
}

fn data_type_name(t: &SqlType) -> String {
    eval::sql_type_to_string(t)
}

/// RT: a tabela tem trigger habilitado do tipo/evento (usado para decidir INSTEAD OF).
fn has_triggers(
    engine: &Engine,
    meta: &TableMeta,
    event: CatTriggerEvent,
    timing: CatTriggerTiming,
) -> bool {
    let cat = engine.catalog.lock().unwrap();
    cat.list_triggers_for_table(&meta.database, &meta.schema, &meta.name)
        .iter()
        .any(|t| !t.is_disabled && t.timing == timing && t.events.contains(&event))
}

#[allow(clippy::too_many_arguments)]
fn fire_triggers(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    event: CatTriggerEvent,
    timing: CatTriggerTiming,
    inserted: &[Vec<SqlValue>],
    deleted: &[Vec<SqlValue>],
    out: &mut ExecResult,
) -> CasResult<()> {
    if session.trigger_depth >= 16 {
        return Ok(());
    }
    let triggers = {
        let cat = engine.catalog.lock().unwrap();
        cat.list_triggers_for_table(&meta.database, &meta.schema, &meta.name)
    };
    let matching: Vec<TriggerMeta> = triggers
        .into_iter()
        .filter(|t| !t.is_disabled && t.timing == timing && t.events.contains(&event))
        .collect();
    if matching.is_empty() {
        return Ok(());
    }

    let prev_inserted = session.temp_tables.remove("inserted");
    let prev_deleted = session.temp_tables.remove("deleted");
    session
        .temp_tables
        .insert("inserted".into(), (meta.clone(), inserted.to_vec()));
    session
        .temp_tables
        .insert("deleted".into(), (meta.clone(), deleted.to_vec()));
    session.trigger_depth += 1;
    session.strict_depth += 1;

    let mut run_res = Ok(());
    let set_scope = session.set_scope_save(); // RT2
    for trig in matching {
        let stmts = match parse_sql(&preprocess_sql(&trig.body_sql)) {
            Ok(s) => s,
            Err(e) => {
                run_res = Err(e);
                break;
            }
        };
        if let Err(e) =
            procedural::exec_statements(engine, session, &stmts, Some(&trig.body_sql), out)
        {
            run_res = Err(e);
            break;
        }
    }

    session.set_scope_end(engine, set_scope, run_res.is_err()); // RT2
    session.trigger_depth -= 1;
    session.strict_depth -= 1;
    session.temp_tables.remove("inserted");
    session.temp_tables.remove("deleted");
    if let Some(pi) = prev_inserted {
        session.temp_tables.insert("inserted".into(), pi);
    }
    if let Some(pd) = prev_deleted {
        session.temp_tables.insert("deleted".into(), pd);
    }
    run_res
}

// ============================================================================
// DDL Execution Helpers
// ============================================================================

fn convert_ref_action(a: Option<AstRefAction>) -> CatRefAction {
    match a {
        Some(AstRefAction::Cascade) => CatRefAction::Cascade,
        Some(AstRefAction::SetNull) => CatRefAction::SetNull,
        Some(AstRefAction::SetDefault) => CatRefAction::SetDefault,
        _ => CatRefAction::NoAction,
    }
}

/// CAT2: columns declared with a user-defined alias type (`c tipo1 [NULL]`) take the alias base type and nullability.
pub(crate) fn apply_alias_types(cat: &CatalogManager, db: &str, ast_cols: &[AstColumnDef], cols: &mut [ColumnMeta]) {
    for (ac, cm) in ast_cols.iter().zip(cols.iter_mut()) {
        if let Some(AstDataType::Custom(o)) = &ac.data_type {
            if let Some(ut) = cat.find_user_type(db, o.schema(), o.name()) {
                if !ut.is_table_type {
                    let explicit_null = ac.constraints.iter().any(|c| matches!(c, ColumnConstraint::Null));
                    cm.apply_user_type(ut, explicit_null);
                }
            }
        }
    }
}

fn convert_column_defs(
    table_schema: &str,
    table_name: &str,
    ast_cols: &[AstColumnDef],
    ast_table_constraints: &[TableConstraint],
) -> (Vec<ColumnMeta>, Vec<ConstraintMeta>) {
    let mut cols = Vec::with_capacity(ast_cols.len());
    let mut constraints = Vec::new();

    for c in ast_cols {
        let type_str = c
            .data_type
            .as_ref()
            .map(data_type_to_string)
            .unwrap_or_else(|| "sql_variant".into());
        let mut nullable = true;
        let mut is_pk = false;
        let mut identity: Option<(i64, i64)> = None;
        let mut default_expr: Option<String> = None;

        for cc in &c.constraints {
            apply_column_constraint(
                table_schema,
                table_name,
                &c.name,
                None,
                cc,
                &mut nullable,
                &mut is_pk,
                &mut identity,
                &mut default_expr,
                &mut constraints,
            );
        }

        let mut col_meta = ColumnMeta::new(&c.name, type_str, nullable, is_pk);
        if let Some((seed, inc)) = identity {
            col_meta = col_meta.with_identity(seed, inc);
        }
        if let Some(def) = default_expr {
            col_meta = col_meta.with_default(def);
        }
        if let Some(ref comp) = c.computed {
            col_meta = col_meta.with_computed(expr_to_sql(&comp.expr), comp.persisted);
        }
        cols.push(col_meta);
    }

    for (idx, tc) in ast_table_constraints.iter().enumerate() {
        constraints.push(convert_table_constraint(table_schema, table_name, idx, tc));
    }

    (cols, constraints)
}

#[allow(clippy::too_many_arguments)]
fn apply_column_constraint(
    table_schema: &str,
    table_name: &str,
    col_name: &str,
    explicit_name: Option<&str>,
    cc: &ColumnConstraint,
    nullable: &mut bool,
    is_pk: &mut bool,
    identity: &mut Option<(i64, i64)>,
    default_expr: &mut Option<String>,
    constraints: &mut Vec<ConstraintMeta>,
) {
    match cc {
        ColumnConstraint::NotNull => *nullable = false,
        ColumnConstraint::Null => *nullable = true,
        ColumnConstraint::PrimaryKey { clustered } => {
            *is_pk = true;
            *nullable = false;
            let cname = explicit_name
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("PK_{}", table_name));
            constraints.push(ConstraintMeta::primary_key(
                cname,
                table_schema,
                table_name,
                vec![col_name.to_string()],
                clustered.unwrap_or(true),
            ));
        }
        ColumnConstraint::Unique { clustered } => {
            let cname = explicit_name
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("UQ_{}_{}", table_name, col_name));
            constraints.push(ConstraintMeta::unique(
                cname,
                table_schema,
                table_name,
                vec![col_name.to_string()],
                clustered.unwrap_or(false),
            ));
        }
        ColumnConstraint::Identity { seed, increment } => {
            *identity = Some((*seed, *increment));
            *nullable = false;
        }
        ColumnConstraint::Default(expr) => {
            *default_expr = Some(expr_to_sql(expr));
        }
        ColumnConstraint::Check(expr) => {
            let cname = explicit_name
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("CK_{}_{}", table_name, col_name));
            constraints.push(ConstraintMeta::check(
                cname,
                table_schema,
                table_name,
                expr_to_sql(expr),
            ));
        }
        ColumnConstraint::ForeignKey {
            ref_table,
            ref_columns,
            on_delete,
            on_update,
        } => {
            let cname = explicit_name
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("FK_{}_{}", table_name, col_name));
            constraints.push(ConstraintMeta::foreign_key(
                cname,
                table_schema,
                table_name,
                vec![col_name.to_string()],
                ref_table.schema().unwrap_or("dbo"),
                ref_table.name(),
                ref_columns.clone(),
                convert_ref_action(*on_delete),
                convert_ref_action(*on_update),
            ));
        }
        ColumnConstraint::Collate(_) => {}
        ColumnConstraint::Named { name, constraint } => {
            apply_column_constraint(
                table_schema,
                table_name,
                col_name,
                Some(name),
                constraint,
                nullable,
                is_pk,
                identity,
                default_expr,
                constraints,
            );
        }
    }
}

fn convert_table_constraint(
    table_schema: &str,
    table_name: &str,
    idx: usize,
    tc: &TableConstraint,
) -> ConstraintMeta {
    match tc {
        TableConstraint::PrimaryKey {
            name,
            clustered,
            columns,
        } => {
            let cols: Vec<String> = columns
                .iter()
                .filter_map(|o| match &o.expr {
                    Expr::Identifier(s) => Some(s.clone()),
                    Expr::CompoundIdentifier(p) => p.last().cloned(),
                    _ => None,
                })
                .collect();
            ConstraintMeta::primary_key(
                name.clone().unwrap_or_else(|| format!("PK_{}", table_name)),
                table_schema,
                table_name,
                cols,
                clustered.unwrap_or(true),
            )
        }
        TableConstraint::Unique {
            name,
            clustered,
            columns,
        } => {
            let cols: Vec<String> = columns
                .iter()
                .filter_map(|o| match &o.expr {
                    Expr::Identifier(s) => Some(s.clone()),
                    Expr::CompoundIdentifier(p) => p.last().cloned(),
                    _ => None,
                })
                .collect();
            ConstraintMeta::unique(
                name.clone()
                    .unwrap_or_else(|| format!("UQ_{}_{}", table_name, idx)),
                table_schema,
                table_name,
                cols,
                clustered.unwrap_or(false),
            )
        }
        TableConstraint::ForeignKey {
            name,
            columns,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
        } => ConstraintMeta::foreign_key(
            name.clone()
                .unwrap_or_else(|| format!("FK_{}_{}", table_name, idx)),
            table_schema,
            table_name,
            columns.clone(),
            ref_table.schema().unwrap_or("dbo"),
            ref_table.name(),
            ref_columns.clone(),
            convert_ref_action(*on_delete),
            convert_ref_action(*on_update),
        ),
        TableConstraint::Check { name, expr } => ConstraintMeta::check(
            name.clone()
                .unwrap_or_else(|| format!("CK_{}_{}", table_name, idx)),
            table_schema,
            table_name,
            expr_to_sql(expr),
        ),
        TableConstraint::Default {
            name,
            expr,
            for_column,
        } => ConstraintMeta::default_constraint(
            name.clone()
                .unwrap_or_else(|| format!("DF_{}_{}", table_name, for_column)),
            table_schema,
            table_name,
            for_column,
            expr_to_sql(expr),
        ),
    }
}

pub fn build_temp_table_meta(
    name: &str,
    columns: &[AstColumnDef],
    constraints: &[TableConstraint],
    db: &str,
) -> TableMeta {
    let (cols, cons) = convert_column_defs("dbo", name, columns, constraints);
    TableMeta {
        object_id: 0,
        database: db.to_string(),
        schema: "dbo".to_string(),
        name: name.to_string(),
        columns: cols,
        constraints: cons,
        indexes: Vec::new(),
        storage_key: name.to_ascii_lowercase(),
        created_at_ms: 0,
        modified_at_ms: 0,
        partition_map: None,
    }
}

fn exec_create_table(
    engine: &Engine,
    session: &mut SessionState,
    name: &ObjectName,
    columns: &[AstColumnDef],
    constraints: &[TableConstraint],
    out: &mut ExecResult,
) -> CasResult<()> {
    let raw_name = name.name();
    if name.parts.len() == 1 && raw_name.starts_with('#') {
        let key = raw_name.to_ascii_lowercase();
        if session.temp_tables.contains_key(&key) {
            // RT2: #temp duplicada na sessao => 2714
            return Err(CasError::Sql {
                number: 2714,
                message: format!("There is already an object named '{}' in the database.", raw_name),
            });
        }
        let meta = build_temp_table_meta(raw_name, columns, constraints, "tempdb");
        session.temp_tables.insert(key, (meta, Vec::new()));
        out.message = format!("Temp table '{}' created.", raw_name);
        return Ok(());
    }

    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let (mut cols, cons) = convert_column_defs(&schema, raw_name, columns, constraints);

    let mut cat = engine.catalog.lock().unwrap();
    let pre_snap = session
        .current_txn
        .map(|_| cat.ddl_capture(&db, &schema, raw_name));
    apply_alias_types(&cat, &db, columns, &mut cols); // CAT2
    let meta = cat.create_table_with_constraints(&db, &schema, raw_name, cols, cons)?;

    // Also create backing B-Tree indexes in StorageManager for any PK / UNIQUE indexes
    for idx in &meta.indexes {
        let col_names: Vec<String> = idx.columns.iter().map(|c| c.name.clone()).collect();
        let col_idxs: Vec<usize> = col_names
            .iter()
            .filter_map(|cn| {
                meta.columns
                    .iter()
                    .position(|mc| mc.name.eq_ignore_ascii_case(cn))
            })
            .collect();
        if !col_idxs.is_empty() {
            let storage_idx_name = format!("{}::{}", meta.storage_key, idx.name);
            let kind = if idx.is_unique {
                IndexKind::Unique
            } else if idx.is_clustered {
                IndexKind::Clustered
            } else {
                IndexKind::Nonclustered
            };
            let smeta = StorageIndexMeta::new(
                storage_idx_name,
                meta.storage_key.clone(),
                col_names,
                col_idxs,
                kind,
            );
            let _ = cat.storage().create_index(smeta);
        }
    }

    if let Some(tid) = session.current_txn {
        let post_snap = cat.ddl_capture(&meta.database, &meta.schema, &meta.name);
        let wal_payload = encode_wal_ddl_payload(meta.storage_key.clone(), post_snap, Vec::new());
        {
            let mut wal = engine.wal.lock().unwrap();
            wal.append(tid.0, WalRecordType::CreateTable { table: wal_payload })?;
            wal.flush()?;
        }
        if let Some(snap) = pre_snap {
            engine.txn.lock().unwrap().record_undo(
                tid,
                UndoEntry::Ddl {
                    snaps: vec![snap],
                    rows: Vec::new(),
                },
            )?;
        } else {
            engine.txn.lock().unwrap().record_undo(
                tid,
                UndoEntry::CreateTable {
                    schema: meta.schema.clone(),
                    table: meta.name.clone(),
                },
            )?;
        }
    }

    out.message = format!("Table '{}' created.", raw_name);
    Ok(())
}

fn exec_alter_table(
    engine: &Engine,
    session: &mut SessionState,
    name: &ObjectName,
    actions: &[AlterTableAction],
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let tbl_name = name.name();

    // `#temp` vive na sessão, não no catálogo: antes todo `ALTER TABLE #t` dava 208 (NEO5B r19).
    // ponytail: só ADD/DROP de coluna e de constraint; ALTER COLUMN, CHECK/NOCHECK e REBUILD em `#temp` seguem dando 208.
    let key = tbl_name.to_ascii_lowercase();
    if name.parts.len() == 1 && tbl_name.starts_with('#') && session.temp_tables.contains_key(&key) {
        for act in actions {
            match act {
                AlterTableAction::AddColumn(cdef) => {
                    let (cols, cons) = convert_column_defs("dbo", tbl_name, std::slice::from_ref(cdef), &[]);
                    let Some(col) = cols.into_iter().next() else { continue };
                    let (meta, rows) = session.temp_tables.get(&key).unwrap();
                    if meta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(&col.name)) {
                        return Err(CasError::Sql {
                            number: 2705,
                            message: format!("Column names in each table must be unique. Column name '{}' in table '{}' is specified more than once.", col.name, tbl_name),
                        });
                    }
                    // linhas existentes: o DEFAULT só entra em coluna NOT NULL (sem `WITH VALUES`, como no SQL Server)
                    let fill = match (&col.default_expr, col.nullable) {
                        (Some(d), false) => eval_sql_scalar_expr(engine, session, d, &RowContext::empty())?,
                        (None, false) if !rows.is_empty() => {
                            return Err(CasError::Sql {
                                number: 4901,
                                message: format!("ALTER TABLE only allows columns to be added that can contain nulls, or have a DEFAULT definition specified, or the column being added is an identity or timestamp column, or alternatively if none of the previous conditions are satisfied the table must be empty to allow addition of this last column. Column '{}' cannot be added to non-empty table '{}' because it does not satisfy these conditions.", col.name, tbl_name),
                            });
                        }
                        _ => SqlValue::Null,
                    };
                    let (meta, rows) = session.temp_tables.get_mut(&key).unwrap();
                    meta.columns.push(col);
                    meta.constraints.extend(cons);
                    rows.iter_mut().for_each(|r| r.push(fill.clone()));
                }
                AlterTableAction::AddConstraint(tc) => {
                    let con = convert_table_constraint("dbo", tbl_name, 0, tc);
                    let meta = &mut session.temp_tables.get_mut(&key).unwrap().0;
                    // o INSERT lê o DEFAULT da coluna, não da constraint (como o catálogo faz em `add_constraint_in_db`)
                    if let ConstraintKind::Default { column, expr_sql } = &con.kind {
                        if let Some(c) = meta.columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(column)) {
                            c.default_expr = Some(expr_sql.clone());
                        }
                    }
                    meta.constraints.push(con);
                }
                AlterTableAction::DropColumn(cols) => {
                    let (meta, rows) = session.temp_tables.get_mut(&key).unwrap();
                    for c in cols {
                        let Some(i) = meta.columns.iter().position(|m| m.name.eq_ignore_ascii_case(c)) else {
                            return Err(CasError::Sql {
                                number: 4924,
                                message: format!("ALTER TABLE DROP COLUMN failed because column '{}' does not exist in table '{}'.", c, tbl_name),
                            });
                        };
                        meta.columns.remove(i);
                        rows.iter_mut().filter(|r| i < r.len()).for_each(|r| {
                            r.remove(i);
                        });
                    }
                }
                AlterTableAction::DropConstraint(cons) => {
                    let meta = &mut session.temp_tables.get_mut(&key).unwrap().0;
                    meta.constraints.retain(|m| !cons.iter().any(|c| c.eq_ignore_ascii_case(&m.name)));
                }
                _ => {
                    return Err(CasError::Sql { number: 208, message: format!("Invalid object name '{}'.", tbl_name) });
                }
            }
        }
        out.message = format!("Temp table '{}' altered.", tbl_name);
        return Ok(());
    }

    let mut cat = engine.catalog.lock().unwrap();
    for act in actions {
        match act {
            AlterTableAction::AddColumn(cdef) => {
                let (mut cols, cons) = convert_column_defs(&schema, tbl_name, std::slice::from_ref(cdef), &[]);
                apply_alias_types(&cat, &db, std::slice::from_ref(cdef), &mut cols); // CAT2
                if let Some(col) = cols.into_iter().next() {
                    cat.alter_table_add_column_in_db(&db, &schema, tbl_name, col)?;
                }
                for con in cons {
                    cat.add_constraint_in_db(&db, &schema, tbl_name, con)?;
                }
            }
            AlterTableAction::AddConstraint(tc) => {
                let con = convert_table_constraint(&schema, tbl_name, 0, tc);
                cat.add_constraint_in_db(&db, &schema, tbl_name, con)?;
            }
            AlterTableAction::AlterColumn {
                name: cname,
                data_type,
                nullable,
            } => {
                let col = ColumnMeta::new(
                    cname,
                    data_type_to_string(data_type),
                    nullable.unwrap_or(true),
                    false,
                );
                cat.alter_table_alter_column_in_db(&db, &schema, tbl_name, col)?;
            }
            AlterTableAction::DropColumn(cols) => {
                for c in cols {
                    cat.alter_table_drop_column_in_db(&db, &schema, tbl_name, c)?;
                }
            }
            AlterTableAction::DropConstraint(cons) => {
                for c in cons {
                    cat.drop_constraint_in_db(&db, &schema, tbl_name, c)?;
                }
            }
            // W1: new parser actions; execution is left to the exec owners (W3/W4).
            // CHECK/NOCHECK CONSTRAINT, ENABLE/DISABLE TRIGGER and REBUILD are accepted as no-ops for now.
            AlterTableAction::Rebuild => {}
            // RT: CHECK/NOCHECK CONSTRAINT com efeito real (is_disabled lido por validate_row_constraints).
            // ponytail: recria a constraint (object_id novo) porque cassql-catalog nao expoe setter; FK/CHECK nao tem indice.
            AlterTableAction::CheckConstraint { names, enable } => {
                let all: Vec<ConstraintMeta> = cat
                    .list_constraints_in_db(&db, Some(&schema), Some(tbl_name))
                    .into_iter()
                    .filter(|c| {
                        matches!(c.kind, ConstraintKind::ForeignKey { .. } | ConstraintKind::Check { .. })
                    })
                    .collect();
                let targets: Vec<ConstraintMeta> = if names.is_empty() {
                    all
                } else {
                    let mut v = Vec::new();
                    for n in names {
                        match all.iter().find(|c| c.name.eq_ignore_ascii_case(n)) {
                            Some(c) => v.push(c.clone()),
                            None => {
                                return Err(CasError::Sql {
                                    number: 4917,
                                    message: format!(
                                        "Constraint '{}' does not exist.",
                                        n
                                    ),
                                })
                            }
                        }
                    }
                    v
                };
                for mut c in targets {
                    if c.is_disabled == !*enable {
                        continue;
                    }
                    cat.drop_constraint_in_db(&db, &schema, tbl_name, &c.name)?;
                    c.is_disabled = !*enable;
                    cat.add_constraint_in_db(&db, &schema, tbl_name, c)?;
                }
            }
            // RT: ALTER TABLE ... ENABLE/DISABLE TRIGGER
            AlterTableAction::EnableTrigger { names, enable } => {
                let trigs = cat.list_triggers_for_table(&db, &schema, tbl_name);
                for t in trigs {
                    if names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&t.name)) {
                        cat.set_trigger_disabled(&db, &t.schema, &t.name, !*enable)?;
                    }
                }
            }
            AlterTableAction::DropColumnIfExists(cols) => {
                for c in cols {
                    // ponytail: existence probed by attempting the drop; "not found" errors are swallowed.
                    let _ = cat.alter_table_drop_column_in_db(&db, &schema, tbl_name, c);
                }
            }
            AlterTableAction::DropConstraintIfExists(cons) => {
                for c in cons {
                    let _ = cat.drop_constraint_in_db(&db, &schema, tbl_name, c);
                }
            }
            // W1: end
        }
    }
    out.message = format!("Table '{}' altered.", name.full_name());
    Ok(())
}

fn exec_drop_table(
    engine: &Engine,
    session: &mut SessionState,
    if_exists: bool,
    names: &[ObjectName],
    out: &mut ExecResult,
) -> CasResult<()> {
    for obj in names {
        let raw_name = obj.name();
        if obj.parts.len() == 1 && raw_name.starts_with('#') {
            let key = raw_name.to_ascii_lowercase();
            if session.temp_tables.remove(&key).is_none() && !if_exists {
                return Err(CasError::Sql {
                    number: 3701,
                    message: format!("Cannot drop the table '{}', because it does not exist.", raw_name),
                });
            }
            continue;
        }
        let db = obj.database().unwrap_or(&session.current_db).to_string();
        let schema = obj.schema().unwrap_or("dbo").to_string();
        let mut cat = engine.catalog.lock().unwrap();
        if !cat.table_exists_in_db(&db, &schema, raw_name) {
            if if_exists {
                continue;
            }
            return Err(CasError::Sql {
                number: 3701,
                message: format!(
                    "Cannot drop the table '{}', because it does not exist.",
                    obj.full_name()
                ),
            });
        }
        if let Some(tid) = session.current_txn {
            if let Some(tmeta) = cat.get_table_in_db(&db, &schema, raw_name).cloned() {
                let snap = cat.ddl_capture(&db, &schema, raw_name);
                let saved_rows: Vec<(u64, u16, Vec<u8>)> = cat
                    .storage_ref()
                    .scan_rows_with_ids(&tmeta.storage_key)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(r, b)| (r.page_id, r.slot_id, b))
                    .collect();
                let wal_payload = encode_wal_ddl_payload(tmeta.storage_key, snap, saved_rows);
                let mut wal = engine.wal.lock().unwrap();
                wal.append(tid.0, WalRecordType::DropTable { table: wal_payload })?;
                wal.flush()?;
            }
        }
        cat.drop_table_in_db(&db, &schema, raw_name)?;
    }
    out.message = "Table(s) dropped.".into();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_create_index(
    engine: &Engine,
    session: &mut SessionState,
    unique: bool,
    clustered: Option<bool>,
    name: &str,
    table: &ObjectName,
    columns: &[OrderByExpr],
    include: &[String],
    where_clause: Option<&Expr>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = table.database().unwrap_or(&session.current_db).to_string();
    let schema = table.schema().unwrap_or("dbo").to_string();
    let tbl_name = table.name();

    // CAT2: CREATE INDEX sobre #temp / @tabela (escopo da sessão).
    // ponytail: o índice só é registrado no metadado da tabela temporária; as linhas ficam em memória sem B-Tree
    // e UNIQUE não é imposto. Subir para índice real se alguém depender de unicidade em #temp.
    if table.parts.len() == 1 && (tbl_name.starts_with('#') || tbl_name.starts_with('@')) {
        let key = tbl_name.to_ascii_lowercase();
        let Some((tmeta, _)) = session.temp_tables.get_mut(&key) else {
            return Err(CasError::Sql {
                number: 1088,
                message: format!("Cannot find the object \"{}\" because it does not exist or you do not have permissions.", tbl_name),
            });
        };
        let mut icols = Vec::new();
        for o in columns {
            let cname = match &o.expr {
                Expr::Identifier(s) => s.clone(),
                Expr::CompoundIdentifier(p) => p.last().cloned().unwrap_or_default(),
                _ => continue,
            };
            if !tmeta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(&cname)) {
                return Err(CasError::Sql {
                    number: 1911,
                    message: format!("Column '{}' does not exist in table '{}'.", cname, tbl_name),
                });
            }
            icols.push(IndexColumnMeta { name: cname, is_descending: o.asc == Some(false) });
        }
        if tmeta.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name)) {
            return Err(CasError::Sql {
                number: 1913,
                message: format!("The operation failed because an index or statistics with name '{}' already exists on table '{}'.", name, tbl_name),
            });
        }
        tmeta.indexes.push(IndexCatalogMeta {
            index_id: 0,
            database: "tempdb".into(),
            schema: tmeta.schema.clone(),
            table: tmeta.name.clone(),
            name: name.to_string(),
            is_unique: unique,
            is_clustered: clustered.unwrap_or(false),
            is_primary_key: false,
            is_unique_constraint: false,
            columns: icols,
            include_columns: include.to_vec(),
            filter_expr: where_clause.map(expr_to_sql),
            is_disabled: false,
        });
        out.message = format!("Index '{}' created.", name);
        return Ok(());
    }

    let idx_cols: Vec<IndexColumnMeta> = columns
        .iter()
        .filter_map(|o| {
            let cname = match &o.expr {
                Expr::Identifier(s) => s.clone(),
                Expr::CompoundIdentifier(p) => p.last().cloned()?,
                _ => return None,
            };
            Some(IndexColumnMeta {
                name: cname,
                is_descending: o.asc == Some(false),
            })
        })
        .collect();

    let mut cat = engine.catalog.lock().unwrap();
    let tbl_meta = cat
        .get_table_in_db(&db, &schema, tbl_name)
        .cloned()
        .ok_or_else(|| CasError::Sql {
            number: 1088,
            message: format!("Cannot find the object \"{}\".", table.full_name()),
        })?;

    let col_names: Vec<String> = idx_cols.iter().map(|c| c.name.clone()).collect();
    let col_idxs: Vec<usize> = col_names
        .iter()
        .map(|cn| {
            tbl_meta
                .columns
                .iter()
                .position(|mc| mc.name.eq_ignore_ascii_case(cn))
                .ok_or_else(|| CasError::Sql {
                    number: 1911,
                    message: format!("Column '{}' does not exist in table '{}'.", cn, tbl_name),
                })
        })
        .collect::<CasResult<_>>()?;

    let cat_idx = IndexCatalogMeta {
        index_id: 0,
        database: db.clone(),
        schema: tbl_meta.schema.clone(),
        table: tbl_meta.name.clone(),
        name: name.to_string(),
        is_unique: unique,
        is_clustered: clustered.unwrap_or(false),
        is_primary_key: false,
        is_unique_constraint: false,
        columns: idx_cols,
        include_columns: include.to_vec(),
        filter_expr: where_clause.map(expr_to_sql),
        is_disabled: false,
    };
    cat.create_index_in_db(&db, cat_idx)?;

    // Build and populate real B-Tree index over all existing rows in StorageManager!
    let storage_idx_name = format!("{}::{}", tbl_meta.storage_key, name);
    let kind = if unique {
        IndexKind::Unique
    } else if clustered.unwrap_or(false) {
        IndexKind::Clustered
    } else if where_clause.is_some() {
        IndexKind::Filtered
    } else {
        IndexKind::Nonclustered
    };
    let mut smeta = StorageIndexMeta::new(
        storage_idx_name.clone(),
        tbl_meta.storage_key.clone(),
        col_names,
        col_idxs,
        kind,
    );
    smeta.unique = unique;
    cat.storage().create_index(smeta)?;

    let existing_rows = cat.storage_ref().scan_rows_with_ids(&tbl_meta.storage_key)?;
    for (rid, raw) in existing_rows {
        let vals: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap_or_default();
        if let Err(e) = cat
            .storage()
            .maintain_indexes_on_insert(&tbl_meta.storage_key, &vals, rid)
        {
            let _ = cat.storage().drop_index(&storage_idx_name);
            let _ = cat.drop_index_in_db(&db, &schema, tbl_name, name);
            return Err(e);
        }
    }

    out.message = format!("Index '{}' created.", name);
    Ok(())
}

fn exec_drop_index(
    engine: &Engine,
    session: &SessionState,
    if_exists: bool,
    name: &str,
    table: Option<&ObjectName>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    let Some(tbl_obj) = table else {
        if if_exists {
            return Ok(());
        }
        return Err(CasError::Invalid("DROP INDEX requires ON <table>".into()));
    };
    let db = tbl_obj.database().unwrap_or(&session.current_db).to_string();
    let schema = tbl_obj.schema().unwrap_or("dbo").to_string();
    let tbl_name = tbl_obj.name();

    if let Some(tbl_meta) = cat.get_table_in_db(&db, &schema, tbl_name).cloned() {
        let storage_idx_name = format!("{}::{}", tbl_meta.storage_key, name);
        let _ = cat.storage().drop_index(&storage_idx_name);
        if let Err(e) = cat.drop_index_in_db(&db, &schema, tbl_name, name) {
            if !if_exists {
                return Err(e);
            }
        }
    } else if !if_exists {
        return Err(CasError::Sql {
            number: 3701,
            message: format!("Cannot drop index '{}', table does not exist.", name),
        });
    }
    out.message = format!("Index '{}' dropped.", name);
    Ok(())
}

fn extract_body_after_as(raw_sql: Option<&str>) -> String {
    let Some(sql) = raw_sql else {
        return String::new();
    };
    let Ok(toks) = tokenize_spanned(sql) else {
        return sql.to_string();
    };
    let mut paren_depth = 0i32;
    let mut prev_exec = false;
    for st in &toks {
        // o `AS` de `WITH EXECUTE AS OWNER` não abre o corpo: antes o corpo gravado era `OWNER AS ...` e todo `EXEC` dava 156
        // (NEO5A r19)
        let exec_as = prev_exec;
        prev_exec = matches!(st.token, Token::Exec | Token::Execute);
        match st.token {
            Token::LParen => paren_depth += 1,
            Token::RParen => paren_depth = (paren_depth - 1).max(0),
            Token::As if paren_depth == 0 && !exec_as => {
                let pos = st.span.offset + st.span.len;
                if pos <= sql.len() {
                    return sql[pos..].trim().to_string();
                }
            }
            _ => {}
        }
    }
    sql.to_string()
}

fn convert_proc_params(params: &[ProcParam]) -> Vec<ParamMeta> {
    params
        .iter()
        .map(|p| ParamMeta {
            name: p.name.clone(),
            type_name: data_type_to_string(&p.data_type),
            default_sql: p.default.as_ref().map(expr_to_sql),
            is_output: p.output,
        })
        .collect()
}

/// RT2: marcador da definicao de view criada com `WITH CHECK OPTION` (comentario: o parser o ignora).
const VIEW_CHECK_MARK: &str = "/* WITH CHECK OPTION */";

fn exec_create_or_alter_view(
    engine: &Engine,
    session: &SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let mut def_sql = extract_body_after_as(raw_sql);
    // RT2: WITH CHECK OPTION sai do corpo (senao o SELECT da view nao parseia: erro 156) e vira marcador em
    // comentario, lido por exec_view_dml para impor o 550.
    {
        let t = def_sql.trim_end().trim_end_matches(';').trim_end().to_string();
        let lower = t.to_ascii_lowercase();
        if lower.ends_with("with check option") {
            let cut = t.len() - "with check option".len();
            def_sql = format!("{} {}", t[..cut].trim_end(), VIEW_CHECK_MARK);
        }
    }
    let mut cat = engine.catalog.lock().unwrap();
    let exists = cat.get_view_in_db(&db, &schema, name.name()).is_some();
    if is_alter || (or_alter && exists) {
        cat.alter_view_in_db(&db, &schema, name.name(), &def_sql, None)?;
        out.message = format!("View '{}' altered.", name.full_name());
    } else {
        cat.create_view_in_db(&db, &schema, name.name(), &def_sql, Vec::new())?;
        out.message = format!("View '{}' created.", name.full_name());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_create_or_alter_proc(
    engine: &Engine,
    session: &mut SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    params: &[ProcParam],
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let body_sql = extract_body_after_as(raw_sql);
    let full_def = raw_sql.unwrap_or(&body_sql).trim().to_string();
    let pmeta = ProcedureMeta {
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: name.name().to_string(),
        params: convert_proc_params(params),
        body_sql,
        definition_sql: full_def,
        created_at_ms: 0,
        modified_at_ms: 0,
    };
    if name.parts.len() == 1 && name.name().starts_with('#') {
        let key = name.name().to_ascii_lowercase();
        let exists = session.temp_procs.contains_key(&key);
        if exists && !is_alter && !or_alter {
            return Err(CasError::Sql {
                number: 2714,
                message: format!("There is already an object named '{}' in the database.", name.name()),
            });
        }
        if is_alter && !exists {
            return Err(CasError::Sql { number: 208, message: format!("Invalid object name '{}'.", name.name()) });
        }
        session.temp_procs.insert(key, pmeta);
        out.message = format!("Procedure '{}' {}.", name.name(), if exists { "altered" } else { "created" });
        return Ok(());
    }
    let mut cat = engine.catalog.lock().unwrap();
    let exists = cat.get_procedure_in_db(&db, &schema, name.name()).is_some();
    if is_alter || (or_alter && exists) {
        cat.alter_procedure_in_db(&db, pmeta)?;
        out.message = format!("Procedure '{}' altered.", name.full_name());
    } else {
        cat.create_procedure_in_db(&db, pmeta)?;
        out.message = format!("Procedure '{}' created.", name.full_name());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_create_or_alter_func(
    engine: &Engine,
    session: &SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    params: &[ProcParam],
    returns: &FunctionReturn,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let body_sql = extract_body_after_as(raw_sql);
    let full_def = raw_sql.unwrap_or(&body_sql).trim().to_string();
    let (kind, return_type) = match returns {
        FunctionReturn::Scalar(dt) => (FunctionKind::Scalar, data_type_to_string(dt)),
        FunctionReturn::Table => (FunctionKind::InlineTable, "TABLE".into()),
        FunctionReturn::TableVar { .. } => (FunctionKind::MultiStatementTable, "TABLE".into()),
    };
    let fmeta = FunctionMeta {
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: name.name().to_string(),
        kind,
        params: convert_proc_params(params),
        return_type,
        body_sql,
        definition_sql: full_def,
        created_at_ms: 0,
        modified_at_ms: 0,
    };
    let mut cat = engine.catalog.lock().unwrap();
    let exists = cat.get_function_in_db(&db, &schema, name.name()).is_some();
    if is_alter || (or_alter && exists) {
        cat.alter_function_in_db(&db, fmeta)?;
        out.message = format!("Function '{}' altered.", name.full_name());
    } else {
        cat.create_function_in_db(&db, fmeta)?;
        out.message = format!("Function '{}' created.", name.full_name());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_create_or_alter_trigger(
    engine: &Engine,
    session: &SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    table: &ObjectName,
    timing: AstTriggerTiming,
    events: &[AstTriggerEvent],
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let body_sql = extract_body_after_as(raw_sql);
    let full_def = raw_sql.unwrap_or(&body_sql).trim().to_string();
    let cat_timing = match timing {
        AstTriggerTiming::InsteadOf => CatTriggerTiming::InsteadOf,
        AstTriggerTiming::After | AstTriggerTiming::For => CatTriggerTiming::After,
    };
    let cat_events: Vec<CatTriggerEvent> = events
        .iter()
        .map(|e| match e {
            AstTriggerEvent::Insert => CatTriggerEvent::Insert,
            AstTriggerEvent::Update => CatTriggerEvent::Update,
            AstTriggerEvent::Delete => CatTriggerEvent::Delete,
        })
        .collect();
    let tmeta = TriggerMeta {
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: name.name().to_string(),
        table_schema: table.schema().unwrap_or("dbo").to_string(),
        table_name: table.name().to_string(),
        timing: cat_timing,
        events: cat_events,
        body_sql,
        definition_sql: full_def,
        is_disabled: false,
        created_at_ms: 0,
        modified_at_ms: 0,
    };
    let mut cat = engine.catalog.lock().unwrap();
    let exists = cat.get_trigger_in_db(&db, &schema, name.name()).is_some();
    if is_alter || (or_alter && exists) {
        let _ = cat.drop_trigger_in_db(&db, &schema, name.name());
        cat.create_trigger_in_db(&db, tmeta)?;
        out.message = format!("Trigger '{}' altered.", name.full_name());
    } else {
        cat.create_trigger_in_db(&db, tmeta)?;
        out.message = format!("Trigger '{}' created.", name.full_name());
    }
    Ok(())
}

fn exec_alter_database(
    engine: &Engine,
    name: &str,
    action: &str,
    out: &mut ExecResult,
) -> CasResult<()> {
    let upper = action.to_ascii_uppercase();
    let mut cat = engine.catalog.lock().unwrap();
    if upper.contains("RECOVERY SIMPLE") {
        cat.alter_database_recovery_model(name, RecoveryModel::Simple)?;
    } else if upper.contains("RECOVERY FULL") {
        cat.alter_database_recovery_model(name, RecoveryModel::Full)?;
    } else if upper.contains("RECOVERY BULK_LOGGED") {
        cat.alter_database_recovery_model(name, RecoveryModel::BulkLogged)?;
    } else if upper.contains("OFFLINE") {
        cat.alter_database_state(name, DatabaseState::Offline)?;
    } else if upper.contains("ONLINE") {
        cat.alter_database_state(name, DatabaseState::Online)?;
    }
    out.message = format!("Database '{}' altered.", name);
    Ok(())
}

// ============================================================================
// Real Backup & Restore SQL Execution (wired to cassql-backup!)
// ============================================================================

// BAK: `@var` -> its value; "\u{2}dev:<name>" -> the physical path of the logical device; relative paths
// go to the default backup folder (`<data dir>/Backup`, SERVERPROPERTY('InstanceDefaultBackupPath')).
fn bak_resolve_path(
    engine: &Engine,
    session: &SessionState,
    raw: &str,
) -> CasResult<(PathBuf, Option<String>)> {
    let mut s = raw.to_string();
    let mut dev: Option<String> = None;
    if let Some(v) = s.strip_prefix('@') {
        let key = format!("@{}", v).to_ascii_lowercase();
        s = match session.variables.get(&key) {
            Some(val) if !val.is_null() => val.to_string_repr(),
            _ => {
                return Err(CasError::Sql {
                    number: 137,
                    message: format!("Must declare the scalar variable \"@{}\".", v),
                })
            }
        };
    }
    if let Some(name) = s.strip_prefix('\u{2}').and_then(|x| x.strip_prefix("dev:")) {
        let d = cassql_backup::history::resolve_device(&engine.data_dir, name).ok_or_else(|| CasError::Sql {
            number: 3201,
            message: format!(
                "Cannot open backup device '{}'. Operating system error 2(The system cannot find the file specified.).",
                name
            ),
        })?;
        dev = Some(d.name.clone());
        s = d.physical_name;
    }
    let p = PathBuf::from(s.trim());
    let p = if p.is_absolute() || p.has_root() {
        p
    } else {
        engine.data_dir.join("Backup").join(p)
    };
    Ok((p, dev))
}

// BAK: backup device / history system procedures (called from procedural.rs).
pub(crate) fn bak_exec_proc(
    engine: &Engine,
    name: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let get = |names: &[&str], pos: usize| -> Option<SqlValue> {
        params
            .iter()
            .find(|(n, _, _)| {
                n.as_deref()
                    .map(|p| names.iter().any(|w| p.trim_start_matches('@').eq_ignore_ascii_case(w)))
                    .unwrap_or(false)
            })
            .or_else(|| params.get(pos).filter(|(n, _, _)| n.is_none()))
            .map(|(_, v, _)| v.clone())
            .filter(|v| !v.is_null())
    };
    let sget = |names: &[&str], pos: usize| get(names, pos).map(|v| v.to_string_repr());
    let mut res = ExecResult {
        return_status: Some(0),
        ..Default::default()
    };
    match name {
        "sp_addumpdevice" => {
            let dev_type = sget(&["devtype"], 0).unwrap_or_default();
            if !dev_type.eq_ignore_ascii_case("disk") {
                return Err(CasError::Sql {
                    number: 15024,
                    message: format!("Unsupported device type '{}': only 'disk' backup devices are supported.", dev_type),
                });
            }
            let logical = sget(&["logicalname"], 1).ok_or_else(|| CasError::Sql {
                number: 201,
                message: "Procedure 'sp_addumpdevice' expects parameter '@logicalname', which was not supplied.".into(),
            })?;
            let physical = sget(&["physicalname"], 2).ok_or_else(|| CasError::Sql {
                number: 201,
                message: "Procedure 'sp_addumpdevice' expects parameter '@physicalname', which was not supplied.".into(),
            })?;
            cassql_backup::history::add_device(&engine.data_dir, &logical, &physical)?;
            res.push_info("Command(s) completed successfully.".to_string());
            Ok(res)
        }
        "sp_dropdevice" => {
            let logical = sget(&["logicalname"], 0).unwrap_or_default();
            cassql_backup::history::drop_device(&engine.data_dir, &logical)?;
            Ok(res)
        }
        "sp_helpdevice" => {
            let want = sget(&["devname"], 0);
            let nv = |n| SqlType::NVarChar { max: Some(n) };
            let columns = vec![
                bak_col("device_name", nv(128), false),
                bak_col("physical_name", nv(260), false),
                bak_col("description", nv(255), true),
                bak_col("status", SqlType::Int, true),
                bak_col("cntrltype", SqlType::SmallInt, true),
                bak_col("size", SqlType::Int, true),
            ];
            let devs = cassql_backup::history::list_devices(&engine.data_dir);
            if let Some(w) = &want {
                if !devs.iter().any(|d| d.name.eq_ignore_ascii_case(w)) {
                    return Err(CasError::Sql {
                        number: 15015,
                        message: format!("The logical device '{}' does not exist in sys.backup_devices.", w),
                    });
                }
            }
            let rows = devs
                .into_iter()
                .filter(|d| want.as_deref().is_none_or(|w| d.name.eq_ignore_ascii_case(w)))
                .map(|d| {
                    vec![
                        SqlValue::String(d.name),
                        SqlValue::String(d.physical_name),
                        SqlValue::String("disk, backup device".into()),
                        SqlValue::I32(16),
                        SqlValue::I16(2),
                        SqlValue::I32(0),
                    ]
                })
                .collect();
            res.push_result_set(ResultSet { columns, rows });
            Ok(res)
        }
        "sp_delete_backuphistory" => {
            let oldest = sget(&["oldest_date"], 0);
            cassql_backup::delete_history(&engine.data_dir, oldest.as_deref(), None)?;
            Ok(res)
        }
        _ => {
            let db = sget(&["database_name"], 0).unwrap_or_default();
            cassql_backup::delete_history(&engine.data_dir, None, Some(&db))?;
            Ok(res)
        }
    }
}

fn bak_opt_str(v: &Option<String>) -> String {
    v.clone().unwrap_or_default().trim_matches('\'').to_string()
}

fn exec_backup(
    engine: &Engine,
    session: &SessionState,
    kind: BackupKind,
    database: &str,
    to_disk: &str,
    options: &[BackupOption],
    out: &mut ExecResult,
) -> CasResult<()> {
    // SQL Server default is NOINIT (append): only INIT/FORMAT overwrite.
    let mut opts = BackupOptions {
        backup_type: match kind {
            BackupKind::Log => BackupType::TransactionLog,
            BackupKind::Database => BackupType::Full,
        },
        init: false,
        checksum: false,
        user_name: session.login_name.clone(),
        ..Default::default()
    };
    let mut extra: Vec<String> = Vec::new();
    let mut mirrors: Vec<String> = Vec::new();
    let mut expire_days: Option<i64> = None;
    for opt in options {
        match opt {
            BackupOption::Differential => opts.backup_type = BackupType::Differential,
            BackupOption::CopyOnly => opts.copy_only = true,
            BackupOption::Compression => opts.compression = true,
            BackupOption::NoCompression => opts.compression = false,
            BackupOption::Init | BackupOption::Format => opts.init = true,
            BackupOption::NoInit | BackupOption::NoFormat => opts.init = false,
            BackupOption::Checksum => opts.checksum = true,
            BackupOption::Stats(p) => opts.stats = Some(p.unwrap_or(10).clamp(1, 100) as u8),
            BackupOption::Name(n) => opts.name = Some(n.clone()),
            BackupOption::Description(d) => opts.description = Some(d.clone()),
            BackupOption::Disk(d) => extra.push(d.clone()),
            BackupOption::MirrorDisk(d) => mirrors.push(d.clone()),
            BackupOption::FileSpec(..) => {
                // ponytail: backup parcial (FILE/FILEGROUP): casSQL has one logical filegroup, so it is a full copy
            }
            BackupOption::Custom(k, v) => match k.to_ascii_lowercase().as_str() {
                "medianame" => opts.media_name = Some(bak_opt_str(v)),
                "expiredate" => {
                    let t = bak_opt_str(v);
                    opts.expire_date = Some(t.clone());
                }
                "retaindays" => expire_days = bak_opt_str(v).parse::<i64>().ok(),
                "encryption" => {
                    let cert = bak_opt_str(v);
                    if cert.is_empty() {
                        return Err(CasError::Sql {
                            number: 33111,
                            message: "BACKUP ... WITH ENCRYPTION requires a SERVER CERTIFICATE (ENCRYPTION (ALGORITHM = AES_256, SERVER CERTIFICATE = name))."
                                .into(),
                        });
                    }
                    let key = cassql_exec_backup_cert_key(engine, &cert)?;
                    opts.encryption_key = Some(key);
                    opts.encryptor = Some(cert);
                }
                // BLOCKSIZE, BUFFERCOUNT, MAXTRANSFERSIZE, SKIP, NOSKIP, REWIND, NOREWIND, UNLOAD, NOUNLOAD,
                // NO_CHECKSUM, CONTINUE_AFTER_ERROR, STOP_ON_ERROR, RESTART: accepted, nothing to do
                _ => {}
            },
            _ => {}
        }
    }
    if let Some(d) = expire_days {
        opts.expire_date = Some((cassql_core::det::now_utc() + chrono::Duration::days(d)).to_rfc3339());
    }
    // RECOVERY: SQL Server's default for BACKUP is NO_CHECKSUM
    if opts.backup_type == BackupType::Full && opts.copy_only {
        opts.backup_type = BackupType::Full;
    }

    // target devices (stripe set) and mirrors
    let (first, dev) = bak_resolve_path(engine, session, to_disk)?;
    let mut devices = vec![first];
    for e in &extra {
        devices.push(bak_resolve_path(engine, session, e)?.0);
    }
    let mirror_paths: Vec<PathBuf> = mirrors
        .iter()
        .map(|m| bak_resolve_path(engine, session, m).map(|x| x.0))
        .collect::<CasResult<_>>()?;
    opts.logical_device = dev;
    opts.mirrors = if devices.len() == 1 { mirror_paths } else { Vec::new() };
    opts.all_devices = devices.iter().map(|d| d.display().to_string()).collect();

    let (hdr, canon) = {
        let mut cat = engine.catalog.lock().unwrap();
        let canon = cassql_backup::validate_backup_request(&cat, database, opts.backup_type, opts.copy_only)?;
        cat.storage().checkpoint()?;
        let guid = cassql_core::det::uuid_v4().to_string();
        let n = devices.len() as u32;
        let mut first_hdr = None;
        for (i, dpath) in devices.iter().enumerate() {
            let mut o = opts.clone();
            if n > 1 {
                o.stripe = Some((i as u32, n));
                o.set_guid = Some(guid.clone());
            }
            o.record_history = i == 0;
            let h = backup_database(&cat, &canon, dpath, &o)?;
            if first_hdr.is_none() {
                first_hdr = Some(h);
            }
        }
        (first_hdr.expect("at least one device"), canon)
    };

    // BACKUP LOG ... WITH NORECOVERY (tail-log backup): the database is left RESTORING.
    if kind == BackupKind::Log && options.iter().any(|o| matches!(o, BackupOption::NoRecovery)) {
        let mut cat = engine.catalog.lock().unwrap();
        cat.alter_database_state(&canon, DatabaseState::Restoring)?;
    }
    let kind_txt = if kind == BackupKind::Log { "LOG" } else { "DATABASE" };
    // STATS = n: SQL Server prints "n percent processed." (INFO 3211) as it goes, then the summary.
    if let Some(step) = opts.stats {
        let step = step as u32;
        let mut p = step;
        while p <= 100 {
            out.push_info(format!("{} percent processed.", p));
            p += step;
        }
    }
    let pages = (hdr.backup_size_bytes / 8192).max(1);
    out.push_info(format!(
        "Processed {} pages for database '{}', file '{}' on file {}.",
        pages, canon, canon, hdr.position
    ));
    out.push_info(format!(
        "Processed 2 pages for database '{}', file '{}_log' on file {}.",
        canon, canon, hdr.position
    ));
    let msg = format!(
        "BACKUP {} successfully processed {} pages in 0.001 seconds (casSQL: {} bytes, position={}, compressed={}).",
        kind_txt,
        pages + 2,
        hdr.backup_size_bytes,
        hdr.position,
        hdr.is_compressed
    );
    out.push_info(msg);
    Ok(())
}

// BAK: derives the backup encryption key from a server certificate of the SEC key hierarchy.
fn cassql_exec_backup_cert_key(engine: &Engine, cert: &str) -> CasResult<Vec<u8>> {
    // ponytail: opens its own KeyHierarchy (same keystore file as SEC); share SEC's cache if it becomes pub.
    let kh = cassql_crypto::KeyHierarchy::open(&engine.data_dir, None)?;
    let meta = kh.list_certificates("master").into_iter().find(|c| c.name.eq_ignore_ascii_case(cert));
    match meta {
        None => Err(CasError::Sql {
            number: 33111,
            message: format!("Cannot find server certificate with name '{}'.", cert),
        }),
        Some(m) => kh.decrypt_certificate_private_key("master", &m.name).map_err(|e| CasError::Sql {
            number: 33111,
            message: format!("Cannot use server certificate '{}': {}", cert, e),
        }),
    }
}

fn bak_iso_to_dt(s: &str) -> SqlValue {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| SqlValue::datetime_micros(d.with_timezone(&Utc).timestamp_micros()))
        .unwrap_or(SqlValue::Null)
}

fn bak_col(name: &str, t: SqlType, nullable: bool) -> TypedColumn {
    TypedColumn { name: name.into(), sql_type: t, nullable }
}

fn bak_lsn(v: u64) -> SqlValue {
    SqlValue::Decimal { value: v as i128, scale: 0 }
}

fn exec_restore(
    engine: &Engine,
    session: &SessionState,
    kind: RestoreKind,
    database: Option<&str>,
    from_disk: &str,
    options: &[RestoreOption],
    out: &mut ExecResult,
) -> CasResult<()> {
    let prepare = |cat: &mut CatalogManager| -> CasResult<usize> {
        if !engine.txn.lock().unwrap().active_txns().is_empty() {
            return Err(CasError::Storage("RESTORE requer ausência de transações ativas".into()));
        }
        engine.wal.lock().unwrap().flush()?;
        // O Drop do catálogo substituído não pode regravar IDENTITY, páginas ou índices antigos.
        cat.flush_pending()?;
        cat.storage().checkpoint()?;
        let mut wal = engine.wal.lock().unwrap();
        wal.append(0, WalRecordType::Checkpoint)?;
        wal.flush()?;
        Ok(cat.storage_ref().buffer_pool_stats().capacity)
    };
    let install = |cat: &mut CatalogManager, mut restored: CatalogManager| {
        let wal = engine.wal.clone();
        restored.storage().set_pre_write_hook(Arc::new(move || {
            if let Ok(mut g) = wal.lock() {
                let _ = g.flush();
            }
        }));
        *cat = restored;
    };
    // BAK: `RESTORE DATABASE x [WITH RECOVERY]` without FROM => bring a RESTORING/STANDBY database ONLINE
    if from_disk.is_empty() && matches!(kind, RestoreKind::Database | RestoreKind::Log) {
        let db = database.unwrap_or_default().to_string();
        if options.iter().any(|o| matches!(o, RestoreOption::NoRecovery)) {
            return Ok(());
        }
        let canon = {
            let cat = engine.catalog.lock().unwrap();
            cat.get_database(&db).map(|d| d.name.clone())
        };
        let Some(canon) = canon else {
            return Err(CasError::Sql {
                number: 4319,
                message: format!("RESTORE cannot continue: database '{}' does not exist.", db),
            });
        };
        {
            let mut cat_guard = engine.catalog.lock().unwrap();
            let capacity = prepare(&mut cat_guard)?;
            cassql_backup::complete_recovery_db(&engine.data_dir, &canon)?;
            let restored = CatalogManager::open_for_restore(engine.data_dir.clone(), capacity)?;
            install(&mut cat_guard, restored);
        }
        {
            let mut adm = engine.admin.lock().unwrap();
            let mut acc = adm.db_access(&canon);
            if acc.read_only {
                acc.read_only = false;
                adm.set_db_access(&canon, acc);
            }
        }
        out.push_info(format!("RESTORE DATABASE successfully recovered '{}' (state=ONLINE).", canon));
        return Ok(());
    }

    let (path_buf, _dev) = bak_resolve_path(engine, session, from_disk)?;
    let path = path_buf.as_path();
    let mut file_num = 1usize;
    let mut extra_sources: Vec<PathBuf> = Vec::new();
    for opt in options {
        match opt {
            RestoreOption::File(n) => file_num = (*n as usize).max(1),
            RestoreOption::Disk(d) => extra_sources.push(bak_resolve_path(engine, session, d)?.0),
            _ => {}
        }
    }
    let with_checksum = options.iter().any(|o| matches!(o, RestoreOption::Checksum));

    match kind {
        RestoreKind::HeaderOnly => {
            let headers = restore_headeronly(path)?;
            let nv = |n| SqlType::NVarChar { max: Some(n) };
            let columns = vec![
                bak_col("BackupName", nv(128), true),
                bak_col("BackupDescription", nv(255), true),
                bak_col("BackupType", SqlType::SmallInt, true),
                bak_col("ExpirationDate", SqlType::DateTime, true),
                bak_col("Compressed", SqlType::Bit, true),
                bak_col("Position", SqlType::SmallInt, true),
                bak_col("DeviceType", SqlType::TinyInt, true),
                bak_col("UserName", nv(128), true),
                bak_col("ServerName", nv(128), true),
                bak_col("DatabaseName", nv(128), true),
                bak_col("DatabaseVersion", SqlType::Int, true),
                bak_col("DatabaseCreationDate", SqlType::DateTime, true),
                bak_col("BackupSize", SqlType::Decimal { precision: 20, scale: 0 }, true),
                bak_col("FirstLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("LastLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("CheckpointLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("DatabaseBackupLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("BackupStartDate", SqlType::DateTime, true),
                bak_col("BackupFinishDate", SqlType::DateTime, true),
                bak_col("SortOrder", SqlType::SmallInt, true),
                bak_col("CodePage", SqlType::SmallInt, true),
                bak_col("UnicodeLocaleId", SqlType::Int, true),
                bak_col("UnicodeComparisonStyle", SqlType::Int, true),
                bak_col("CompatibilityLevel", SqlType::TinyInt, true),
                bak_col("SoftwareVendorId", SqlType::Int, true),
                bak_col("SoftwareVersionMajor", SqlType::Int, true),
                bak_col("SoftwareVersionMinor", SqlType::Int, true),
                bak_col("SoftwareVersionBuild", SqlType::Int, true),
                bak_col("MachineName", nv(128), true),
                bak_col("Flags", SqlType::Int, true),
                bak_col("BindingID", SqlType::UniqueIdentifier, true),
                bak_col("RecoveryForkID", SqlType::UniqueIdentifier, true),
                bak_col("Collation", nv(128), true),
                bak_col("FamilyGUID", SqlType::UniqueIdentifier, true),
                bak_col("HasBulkLoggedData", SqlType::Bit, true),
                bak_col("IsSnapshot", SqlType::Bit, true),
                bak_col("IsReadOnly", SqlType::Bit, true),
                bak_col("IsSingleUser", SqlType::Bit, true),
                bak_col("HasBackupChecksums", SqlType::Bit, true),
                bak_col("IsDamaged", SqlType::Bit, true),
                bak_col("BeginsLogChain", SqlType::Bit, true),
                bak_col("HasIncompleteMetaData", SqlType::Bit, true),
                bak_col("IsForceOffline", SqlType::Bit, true),
                bak_col("IsCopyOnly", SqlType::Bit, true),
                bak_col("FirstRecoveryForkID", SqlType::UniqueIdentifier, true),
                bak_col("ForkPointLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("RecoveryModel", nv(60), true),
                bak_col("DifferentialBaseLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("DifferentialBaseGUID", SqlType::UniqueIdentifier, true),
                bak_col("BackupTypeDescription", nv(60), true),
                bak_col("BackupSetGUID", SqlType::UniqueIdentifier, true),
                bak_col("CompressedBackupSize", SqlType::BigInt, true),
                bak_col("Containment", SqlType::TinyInt, true),
                bak_col("KeyAlgorithm", nv(32), true),
                bak_col("EncryptorThumbprint", SqlType::VarBinary { max: Some(20) }, true),
                bak_col("EncryptorType", nv(32), true),
            ];
            let rows = headers
                .into_iter()
                .map(|h| {
                    let guid = uuid::Uuid::parse_str(&h.backup_set_guid)
                        .map(|u| SqlValue::Guid(*u.as_bytes()))
                        .unwrap_or(SqlValue::Null);
                    let kind_letter = if h.backup_kind.is_empty() { "D" } else { h.backup_kind.as_str() };
                    let model = match h.recovery_model {
                        2 => "BULK_LOGGED",
                        3 => "SIMPLE",
                        _ => "FULL",
                    };
                    vec![
                        SqlValue::String(h.backup_name),
                        SqlValue::String(h.backup_description),
                        SqlValue::I16(h.backup_type as i16),
                        h.expiration_date.as_deref().map(bak_iso_to_dt).unwrap_or(SqlValue::Null),
                        SqlValue::Bool(h.is_compressed),
                        SqlValue::I16(h.position as i16),
                        SqlValue::I8(2),
                        SqlValue::String(h.user_name),
                        SqlValue::String(h.server_name.clone()),
                        SqlValue::String(h.database_name),
                        SqlValue::I32(if h.database_version == 0 { cassql_core::version::LEGACY_DATABASE_INTERNAL_VERSION as i32 } else { h.database_version as i32 }),
                        SqlValue::datetime_micros(h.database_creation_ms.saturating_mul(1000)),
                        bak_lsn(h.backup_size_bytes),
                        bak_lsn(h.first_lsn),
                        bak_lsn(h.last_lsn),
                        bak_lsn(h.checkpoint_lsn),
                        bak_lsn(h.database_backup_lsn),
                        bak_iso_to_dt(&h.backup_start_date),
                        bak_iso_to_dt(&h.backup_finish_date),
                        SqlValue::I16(52),
                        SqlValue::I16(1252),
                        SqlValue::I32(1033),
                        SqlValue::I32(196609),
                        SqlValue::I8(h.compatibility_level as i8),
                        // 4608 = Microsoft (value of RESTORE HEADERONLY on a real server)
                        SqlValue::I32(if h.source_format == cassql_backup::BackupSourceFormat::MicrosoftSqlServerMtf { 4608 } else { 0xCA55 }),
                        SqlValue::I32(h.software_version_major as i32),
                        SqlValue::I32(h.software_version_minor as i32),
                        SqlValue::I32(1000),
                        SqlValue::String(h.server_name),
                        SqlValue::I32(512 | if h.has_checksum { 4096 } else { 0 }),
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::String(h.collation),
                        SqlValue::Null,
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(h.has_checksum),
                        SqlValue::Bool(false),
                        SqlValue::Bool(kind_letter == "D" && !h.is_copy_only),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(h.is_copy_only),
                        SqlValue::Null,
                        bak_lsn(0),
                        SqlValue::String(model.into()),
                        if kind_letter == "I" { bak_lsn(h.database_backup_lsn) } else { SqlValue::Null },
                        SqlValue::Null,
                        SqlValue::String(h.backup_type_name),
                        guid,
                        SqlValue::I64(h.compressed_backup_size_bytes as i64),
                        SqlValue::I8(0),
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                    ]
                })
                .collect();
            out.push_result_set(ResultSet { columns, rows });
            Ok(())
        }
        RestoreKind::FileListOnly => {
            let files = restore_filelistonly(path, file_num)?;
            let nv = |n| SqlType::NVarChar { max: Some(n) };
            let columns = vec![
                bak_col("LogicalName", nv(128), true),
                bak_col("PhysicalName", nv(260), true),
                bak_col("Type", SqlType::Char { len: 1 }, true),
                bak_col("FileGroupName", nv(128), true),
                bak_col("Size", SqlType::Decimal { precision: 20, scale: 0 }, true),
                bak_col("MaxSize", SqlType::Decimal { precision: 20, scale: 0 }, true),
                bak_col("FileId", SqlType::BigInt, true),
                bak_col("CreateLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("DropLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("UniqueId", SqlType::UniqueIdentifier, true),
                bak_col("ReadOnlyLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("ReadWriteLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("BackupSizeInBytes", SqlType::Decimal { precision: 20, scale: 0 }, true),
                bak_col("SourceBlockSize", SqlType::Int, true),
                bak_col("FileGroupId", SqlType::Int, true),
                bak_col("LogGroupGUID", SqlType::UniqueIdentifier, true),
                bak_col("DifferentialBaseLSN", SqlType::Decimal { precision: 25, scale: 0 }, true),
                bak_col("DifferentialBaseGUID", SqlType::UniqueIdentifier, true),
                bak_col("IsReadOnly", SqlType::Bit, true),
                bak_col("IsPresent", SqlType::Bit, true),
                bak_col("TDEThumbprint", SqlType::VarBinary { max: Some(32) }, true),
                bak_col("SnapshotUrl", nv(360), true),
            ];
            let rows = files
                .into_iter()
                .map(|f| {
                    vec![
                        SqlValue::String(f.logical_name),
                        SqlValue::String(f.physical_name),
                        SqlValue::String(f.file_type.clone()),
                        f.file_group_name.clone().map(SqlValue::String).unwrap_or(SqlValue::Null),
                        bak_lsn(f.size_bytes),
                        bak_lsn(if f.max_size_bytes < 0 { 35_184_372_080_640 } else { f.max_size_bytes as u64 }),
                        SqlValue::I64(f.file_id as i64),
                        bak_lsn(f.create_lsn),
                        bak_lsn(f.drop_lsn),
                        SqlValue::Null,
                        bak_lsn(0),
                        bak_lsn(0),
                        bak_lsn(if f.is_present { f.size_bytes } else { 0 }),
                        SqlValue::I32(512),
                        SqlValue::I32(f.file_group_id as i32),
                        SqlValue::Null,
                        bak_lsn(0),
                        SqlValue::Null,
                        SqlValue::Bool(f.is_read_only),
                        SqlValue::Bool(f.is_present),
                        SqlValue::Null,
                        SqlValue::Null,
                    ]
                })
                .collect();
            out.push_result_set(ResultSet { columns, rows });
            Ok(())
        }
        RestoreKind::LabelOnly => {
            let lbl = restore_labelonly(path)?;
            let nv = |n| SqlType::NVarChar { max: Some(n) };
            let columns = vec![
                bak_col("MediaName", nv(128), true),
                bak_col("MediaSetId", SqlType::UniqueIdentifier, true),
                bak_col("FamilyCount", SqlType::Int, true),
                bak_col("FamilySequenceNumber", SqlType::Int, true),
                bak_col("MediaFamilyId", SqlType::UniqueIdentifier, true),
                bak_col("MediaSequenceNumber", SqlType::Int, true),
                bak_col("MediaLabelPresent", SqlType::TinyInt, true),
                bak_col("MediaDescription", nv(255), true),
                bak_col("SoftwareName", nv(128), true),
                bak_col("SoftwareVendorId", SqlType::Int, true),
                bak_col("MediaDate", SqlType::DateTime, true),
                bak_col("Mirror_Count", SqlType::Int, true),
                bak_col("IsCompressed", SqlType::Bit, true),
            ];
            let fam = {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&lbl.media_family_id.to_le_bytes());
                SqlValue::Guid(b)
            };
            let media_set = uuid::Uuid::parse_str(&lbl.media_set_id)
                .map(|u| SqlValue::Guid(*u.as_bytes()))
                .unwrap_or_else(|_| fam.clone());
            let rows = vec![vec![
                SqlValue::String(lbl.media_name),
                media_set,
                SqlValue::I32(lbl.family_count as i32),
                SqlValue::I32(lbl.family_sequence_number as i32),
                fam,
                SqlValue::I32(lbl.media_sequence_number as i32),
                SqlValue::I8(lbl.media_label_present as i8),
                SqlValue::String(lbl.media_description),
                SqlValue::String(lbl.software_name),
                SqlValue::I32(lbl.software_vendor_id as i32),
                chrono::DateTime::parse_from_rfc3339(&lbl.media_date)
                    .map(|d| SqlValue::datetime_micros(d.with_timezone(&Utc).timestamp_micros()))
                    .unwrap_or(SqlValue::Null),
                SqlValue::I32(1),
                SqlValue::Bool(false),
            ]];
            out.push_result_set(ResultSet { columns, rows });
            Ok(())
        }
        RestoreKind::VerifyOnly => {
            let vr = cassql_backup::restore_verifyonly_opts(path, file_num, with_checksum)?;
            // Like SQL Server: no result set, only the message "The backup set on file n is valid." (SMO SqlVerify
            // returns false when a result set comes back).
            out.push_info(format!("The backup set on file {} is valid.", vr.checked_file_number));
            Ok(())
        }
        RestoreKind::Database | RestoreKind::Log => {
            let mut opts = RestoreOptions {
                target_db_name: database.map(|s| s.to_string()),
                file_number: file_num,
                is_log_restore: kind == RestoreKind::Log,
                require_checksum: with_checksum,
                user_name: session.login_name.clone(),
                extra_sources: extra_sources.clone(),
                ..Default::default()
            };
            let mut stats: Option<u32> = None;
            for opt in options {
                match opt {
                    RestoreOption::Move {
                        logical_name,
                        physical_path,
                    } => {
                        // MOVE targets are server paths: relative ones go to the default data folder
                        let pp = PathBuf::from(physical_path);
                        let pp = if pp.is_absolute() || pp.has_root() { pp } else { engine.data_dir.join(pp) };
                        opts.file_moves.push((logical_name.clone(), pp));
                    }
                    RestoreOption::Replace => opts.replace = true,
                    RestoreOption::Recovery => opts.recovery_mode = RecoveryMode::Recovery,
                    RestoreOption::NoRecovery => opts.recovery_mode = RecoveryMode::NoRecovery,
                    RestoreOption::Standby(p) => {
                        let sp = PathBuf::from(p);
                        let sp = if sp.is_absolute() || sp.has_root() { sp } else { engine.data_dir.join(sp) };
                        opts.recovery_mode = RecoveryMode::Standby(sp);
                    }
                    RestoreOption::File(n) => opts.file_number = (*n as usize).max(1),
                    RestoreOption::Stats(pct) => {
                        stats = Some(pct.unwrap_or(10).clamp(1, 100));
                        opts.stats_percent = pct.map(|v| v as u8)
                    }
                    RestoreOption::Checksum => opts.checksum = true,
                    RestoreOption::StopAt(ts) => opts.stop_at = Some(ts.clone()),
                    RestoreOption::Custom(k, v) => match k.to_ascii_lowercase().as_str() {
                        "stopatmark" | "stopbeforemark" => opts.stop_mark = Some(bak_opt_str(v)),
                        // KEEP_REPLICATION, KEEP_CDC, PARTIAL, RESTRICTED_USER, MEDIANAME, BLOCKSIZE, BUFFERCOUNT,
                        // MAXTRANSFERSIZE, NOUNLOAD, UNLOAD, REWIND, NOREWIND, CONTINUE_AFTER_ERROR, FILESTREAM: accepted
                        _ => {}
                    },
                    _ => {}
                }
            }
            if opts.checksum && !with_checksum {
                // the engine default is to verify checksums when present; only an explicit WITH CHECKSUM requires them
            }

            // BAK: RESTORE over a database other sessions are using is 3101 (RT keeps the usage registry).
            if let Some(n) = database {
                let me = session.session_id as i32;
                let busy = engine
                    .diag
                    .list_sessions()
                    .iter()
                    .any(|s| s.session_id != me && s.database_name.eq_ignore_ascii_case(n));
                let exists = engine.catalog.lock().unwrap().database_exists(n);
                if busy && exists {
                    return Err(CasError::Sql {
                        number: 3101,
                        message: format!(
                            "Exclusive access could not be obtained because the database '{}' is in use.",
                            n
                        ),
                    });
                }
            }

            // BAK: a backup written by Microsoft SQL Server is imported table by table through the page reader.
            if let Some(ms) = cassql_backup::msbak::MsBackup::open(path)? {
                if kind == RestoreKind::Log || opts.recovery_mode != RecoveryMode::Recovery {
                    return Err(CasError::NotImplemented(
                        "a Microsoft SQL Server backup can only be restored as a full database WITH RECOVERY (no RESTORE LOG, NORECOVERY or STANDBY)".into(),
                    ));
                }
                let allow_fuzzy = options
                    .iter()
                    .any(|o| matches!(o, RestoreOption::Custom(k, _) if k.eq_ignore_ascii_case("CONTINUE_AFTER_ERROR")));
                return attach::exec_restore_ms(engine, session, &ms, &opts, allow_fuzzy, out);
            }

            // Hold catalog lock during restore & reload live CatalogManager immediately after!
            let (report, hist) = {
                let mut cat_guard = engine.catalog.lock().unwrap();
                let capacity = prepare(&mut cat_guard)?;
                let restored = cassql_backup::engine::restore_database_live(
                    path, &engine.data_dir, &opts, capacity,
                );
                if let Err(CasError::Sql { number: 3414, message }) = &restored {
                    cat_guard.storage().require_recovery();
                    engine.wal.lock().unwrap().require_recovery(message.clone());
                }
                let (rep, model_catalog) = restored?;
                install(&mut cat_guard, model_catalog);
                let hist = cassql_backup::history::RestoreRecord {
                    restore_history_id: 0,
                    restore_date: cassql_core::det::now_utc().to_rfc3339(),
                    destination_database_name: rep.db_name.clone(),
                    user_name: session.login_name.clone(),
                    backup_set_uuid: rep.backup_set_guid.clone(),
                    restore_type: match rep.backup_kind.as_str() {
                        "I" => "I",
                        "L" => "L",
                        _ => "D",
                    }
                    .to_string(),
                    replace: opts.replace,
                    recovery: rep.recovery_state == "ONLINE",
                    stop_at: opts.stop_at.clone(),
                    files: rep.restored_files.clone(),
                };
                (rep, hist)
            };
            let _ = cassql_backup::history::append_restore(&engine.data_dir, hist);
            // STANDBY is read-only for everyone: tell ADM's access registry (it caches READ_ONLY per database)
            {
                let ro = report.recovery_state == "STANDBY";
                let mut adm = engine.admin.lock().unwrap();
                let mut acc = adm.db_access(&report.db_name);
                if acc.read_only != ro {
                    acc.read_only = ro;
                    adm.set_db_access(&report.db_name, acc);
                }
            }

            if let Some(step) = stats {
                let mut p = step;
                while p <= 100 {
                    out.push_info(format!("{} percent processed.", p));
                    p += step;
                }
            }
            let pages = (report.rows_restored as u64 / 64).max(1);
            out.push_info(format!(
                "Processed {} pages for database '{}', file '{}' on file {}.",
                pages, report.db_name, report.db_name, opts.file_number
            ));
            let kind_txt = if kind == RestoreKind::Log { "RESTORE LOG" } else { "RESTORE DATABASE" };
            let state = if report.recovery_state == "STANDBY" { "STANDBY" } else { report.recovery_state.as_str() };
            let msg = format!(
                "{} successfully processed {} pages (casSQL: '{}', {} tables, {} rows, state={}).",
                kind_txt, pages + 2, report.db_name, report.tables_restored, report.rows_restored, state
            );
            out.push_info(msg);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn temp_engine_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cassql_exec_test_{}_{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    #[cfg(windows)]
    fn test_cluster_delete_falha_de_flush_preserva_pagina_indice_e_wal() {
        use cassql_core::det::{self, DetSeed};

        for explicit in [false, true] {
            let mut engine = Engine::open(temp_engine_dir("raft_delete_wal_flush")).unwrap();
            engine.execute("CREATE TABLE t(v int); INSERT t VALUES (1), (2); CREATE INDEX ix_t_v ON t(v)").unwrap();
            let mut session = SessionState::default();
            let execute = |session: &mut SessionState, sql: &str| {
                let stmt = cassql_sql_parser::parse_batches(sql).unwrap().pop().unwrap().pop().unwrap();
                det::scope(DetSeed::fresh(), || procedural::execute_scalar_rpc(&engine, session, &stmt))
            };
            if explicit {
                execute(&mut session, "BEGIN TRANSACTION").unwrap();
            }

            let table = engine.catalog.lock().unwrap().storage_key_for("master", "dbo", "t").unwrap();
            let snapshot = || {
                let catalog = engine.catalog.lock().unwrap();
                let storage = catalog.storage_ref();
                let indexes = storage.list_table_indexes(&table);
                let index = &indexes.first().unwrap().name;
                let keys: Vec<_> = [1, 2].map(|v| storage.index_seek(index, &[SqlValue::I32(v)]).unwrap()).into();
                assert!(keys.iter().all(|rows| rows.len() == 1));
                assert!(!storage.has_raft_delete_reservations());
                (storage.scan_rows_with_ids(&table).unwrap(), keys, storage.table_version(&table))
            };
            let before = snapshot();
            let (path, next_lsn) = {
                let mut wal = engine.wal.lock().unwrap();
                wal.flush().unwrap();
                (wal.path().to_path_buf(), wal.next_lsn())
            };
            let disk_before = std::fs::read(&path).unwrap();

            // No Windows, o lock exclusivo bloqueia a escrita por outro handle no flush.
            let lock = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            lock.try_lock().unwrap();
            let result = execute(&mut session, "DELETE FROM t");
            drop(lock);

            assert!(matches!(result, Err(CasError::Io(ref error)) if error.raw_os_error() == Some(33)), "{result:?}");
            assert_eq!(snapshot(), before);
            assert_eq!(std::fs::read(path).unwrap(), disk_before);
            let mut wal = engine.wal.lock().unwrap();
            // Somente BEGIN ou savepoint interno, mais os dois DELETEs; nenhum encerramento.
            assert_eq!(wal.next_lsn(), next_lsn + 3);
            assert!(wal.flush().is_err());
        }
    }

    #[test]
    fn test_cluster_insert_rollback_on_row_lock_timeout() {
        use cassql_core::det::{self, DetSeed};

        let mut engine = Engine::open(temp_engine_dir("raft_insert_lock")).unwrap();
        engine.execute("CREATE TABLE t(v int NOT NULL)").unwrap();
        let (table, page_id) = {
            let cat = engine.catalog.lock().unwrap();
            let table = cat.storage_key_for("master", "dbo", "t").unwrap();
            let page_id = cat.storage_ref().table_pages(&table).unwrap()[0];
            (table, page_id)
        };
        let holder = engine.txn.lock().unwrap().begin();
        let locks = engine.txn.lock().unwrap().lock_manager().clone();
        locks.acquire(holder, LockResource::Table(table.clone()), LockMode::IntentExclusive, 0).unwrap();
        locks.acquire(holder, LockResource::Row(table, page_id, 0), LockMode::Exclusive, 0).unwrap();

        let result = det::scope(DetSeed::fresh(), || engine.execute("INSERT t VALUES (1)"));
        assert!(matches!(result, Err(CasError::Sql { number: 1222, .. })), "{result:?}");
        assert!(engine.execute("SELECT v FROM t").unwrap().result_sets[0].rows.is_empty());

        engine.txn.lock().unwrap().rollback(holder).unwrap();
        let result = det::scope(DetSeed::fresh(), || engine.execute("INSERT t VALUES (1), (NULL)"));
        assert!(matches!(result, Err(CasError::Sql { number: 515, .. })), "{result:?}");
        assert!(engine.execute("SELECT v FROM t").unwrap().result_sets[0].rows.is_empty());
    }

    #[test]
    fn test_cluster_insert_rollback_missing_row_leaves_wal_unaborted() {
        use cassql_core::det::{self, DetSeed};

        let mut engine = Engine::open(temp_engine_dir("raft_insert_undo")).unwrap();
        engine.execute("CREATE TABLE t(v int NOT NULL)").unwrap();
        let mut session = SessionState::default();
        engine.execute_in_session_strict(&mut session, "BEGIN TRAN; INSERT t VALUES (1)").unwrap();
        let tid = session.current_txn.unwrap();
        {
            let mut cat = engine.catalog.lock().unwrap();
            let table = cat.storage_key_for("master", "dbo", "t").unwrap();
            let rows = cat.storage_ref().scan_rows_with_ids(&table).unwrap();
            assert_eq!(rows.len(), 1);
            assert!(cat.storage().delete_row(&table, rows[0].0).unwrap());
        }

        let result = det::scope(DetSeed::fresh(), || rollback_full_txn(&engine, tid));
        assert!(matches!(result, Err(CasError::Storage(ref message)) if message.contains("Linha ausente")), "{result:?}");
        let mut wal = engine.wal.lock().unwrap();
        wal.flush().unwrap();
        let records = wal.read_all().unwrap();
        assert!(records.iter().any(|record| record.txn_id == tid.0 && matches!(record.rtype, WalRecordType::Insert { .. })));
        assert!(!records.iter().any(|record| record.txn_id == tid.0 && matches!(record.rtype, WalRecordType::Abort)));
    }

    #[test]
    fn test_cluster_update_undo_falha_sem_gravar_abort() {
        use cassql_core::det::{self, DetSeed};

        let dir = temp_engine_dir("raft_update_undo");
        let mut engine = Engine::open(dir.clone()).unwrap();
        engine.execute("CREATE TABLE t(v int); INSERT t VALUES (1)").unwrap();
        let mut session = SessionState::default();
        det::scope(DetSeed::fresh(), || {
            engine.execute_in_session_strict(&mut session, "BEGIN TRANSACTION").unwrap();
            engine.execute_in_session_strict(&mut session, "UPDATE t SET v = 2").unwrap();
        });
        let tid = session.current_txn.unwrap();
        {
            let mut cat = engine.catalog.lock().unwrap();
            let table = cat.storage_key_for("master", "dbo", "t").unwrap();
            let rid = cat.storage_ref().scan_rows_with_ids(&table).unwrap()[0].0;
            assert!(cat.storage().delete_row(&table, rid).unwrap());
        }
        let result = det::scope(DetSeed::fresh(), || rollback_full_txn(&engine, tid));
        assert!(matches!(result, Err(CasError::Storage(message)) if message.contains("undo de UPDATE")));
        {
            let mut wal = engine.wal.lock().unwrap();
            wal.flush().unwrap();
            assert!(!wal.read_all().unwrap().iter().any(|record| record.txn_id == tid.0 && matches!(record.rtype, WalRecordType::Abort)));
        }
        drop(engine);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_cluster_replays_values_and_security_files() {
        use cassql_core::det::{self, DetSeed};

        let bootstrap_seed = DetSeed::fresh();
        let query_seed = DetSeed::fresh();
        let security_seed = DetSeed::fresh();
        let mut expected = None;
        for _ in 0..2 {
            let dir = temp_engine_dir("det_cluster");
            let mut eng = det::scope(bootstrap_seed, || Engine::open(dir.clone())).unwrap();
            let (functions, defaults) = det::scope(query_seed, || {
                let functions = eng.execute(
                    "SELECT NEWID(), GETDATE(), SYSDATETIMEOFFSET(), RAND(), CRYPT_GEN_RANDOM(16), NEWSEQUENTIALID()",
                ).unwrap().result_sets;
                eng.execute("CREATE TABLE t(id uniqueidentifier DEFAULT NEWID(), d datetime2 DEFAULT SYSDATETIME())").unwrap();
                assert_eq!(eng.execute("INSERT t DEFAULT VALUES").unwrap().rows_affected, 1);
                (functions, eng.execute("SELECT * FROM t").unwrap().result_sets)
            });
            assert_eq!(functions[0].rows[0].len(), 6);
            assert!(!functions[0].rows[0].iter().any(SqlValue::is_null));
            assert_eq!(defaults[0].rows.len(), 1);
            assert!(!defaults[0].rows[0].iter().any(SqlValue::is_null));

            det::scope(security_seed, || {
                eng.execute("CREATE LOGIN x WITH PASSWORD='Abc!12345678'").unwrap();
                eng.execute("CREATE MASTER KEY ENCRYPTION BY PASSWORD='Mk!StrongPass2026'").unwrap();
            });
            let security = std::fs::read(dir.join("security.json")).unwrap();
            let keys = std::fs::read(dir.join("keystore.json")).unwrap();
            det::read_only_scope(|| {
                let result = eng.execute("INSERT t DEFAULT VALUES");
                assert!(matches!(result, Err(CasError::Sql { number: 3906, .. })), "{result:?}");
                let result = eng.execute("DROP TABLE t");
                assert!(matches!(result, Err(CasError::Sql { number: 3906, .. })), "{result:?}");
                assert_eq!(eng.execute("SELECT * FROM t").unwrap().result_sets, defaults);
            });

            let mut holder = eng.new_session();
            let mut waiter = eng.new_session();
            eng.execute_in_session_strict(&mut holder, "BEGIN TRAN; UPDATE t SET d = SYSDATETIME()").unwrap();
            let result = det::scope(DetSeed::fresh(), || {
                eng.execute_in_session_strict(&mut waiter, "UPDATE t SET d = SYSDATETIME()")
            });
            assert!(matches!(result, Err(CasError::Sql { number: 1222, .. })), "{result:?}");
            eng.execute_in_session_strict(&mut holder, "ROLLBACK").unwrap();
            eng.close_session(&mut holder);
            eng.close_session(&mut waiter);

            if let Some((expected_functions, expected_defaults, expected_security, expected_keys)) = &expected {
                assert_eq!(&functions, expected_functions);
                assert_eq!(&defaults, expected_defaults);
                assert!(security == *expected_security, "security.json divergiu entre os nós");
                assert!(keys == *expected_keys, "keystore.json divergiu entre os nós");
            } else {
                expected = Some((functions, defaults, security, keys));
            }
            drop(eng);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_select_without_from_expressions_functions_and_null_logic() {
        let dir = temp_engine_dir("exprs");
        let mut eng = Engine::open(dir.clone()).unwrap();

        let r = eng
            .execute(
                "SELECT 1 + 2 * 3 AS calc, \
                 LEN('abc   ') AS str_len, \
                 SUBSTRING('casSQL', 4, 3) AS sub, \
                 DATEDIFF(year, '2023-12-31', '2024-01-01') AS yr_diff, \
                 CASE WHEN 10 > 5 THEN 'big' ELSE 'small' END AS sz, \
                 TRY_CAST('nope' AS INT) AS bad_cast, \
                 CONVERT(VARCHAR(20), CAST('2024-03-15' AS DATE), 112) AS ymd, \
                 JSON_VALUE('{\"k\":\"v\"}', '$.k') AS jv, \
                 @@SPID AS spid",
            )
            .unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(7));
        assert_eq!(r.typed_rows[0][1], SqlValue::I64(3));
        assert_eq!(r.typed_rows[0][2], SqlValue::String("SQL".into()));
        assert_eq!(r.typed_rows[0][3], SqlValue::I32(1));
        assert_eq!(r.typed_rows[0][4], SqlValue::String("big".into()));
        assert_eq!(r.typed_rows[0][5], SqlValue::Null);
        assert_eq!(r.typed_rows[0][6], SqlValue::String("20240315".into()));
        assert_eq!(r.typed_rows[0][7], SqlValue::String("v".into()));
        assert_eq!(r.typed_rows[0][8], SqlValue::I16(51));

        // 3-valued NULL logic: NULL = NULL is UNKNOWN (not true), IS NULL is true
        let r2 = eng
            .execute(
                "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END AS eq_null, \
                 CASE WHEN NULL IS NULL THEN 1 ELSE 0 END AS is_null, \
                 CASE WHEN 5 IN (1, NULL, 5) THEN 1 ELSE 0 END AS in_match, \
                 CASE WHEN 5 NOT IN (1, NULL) THEN 1 ELSE 0 END AS not_in_null",
            )
            .unwrap();
        assert_eq!(r2.typed_rows[0][0], SqlValue::I32(0));
        assert_eq!(r2.typed_rows[0][1], SqlValue::I32(1));
        assert_eq!(r2.typed_rows[0][2], SqlValue::I32(1));
        assert_eq!(r2.typed_rows[0][3], SqlValue::I32(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_joins_group_by_having_order_top_offset_set_ops() {
        let dir = temp_engine_dir("joins_agg");
        let mut eng = Engine::open(dir.clone()).unwrap();

        eng.execute("CREATE TABLE depts (id INT PRIMARY KEY, name VARCHAR(50) NOT NULL)")
            .unwrap();
        eng.execute(
            "CREATE TABLE emps (id INT PRIMARY KEY, dept_id INT, name VARCHAR(50), salary INT)",
        )
        .unwrap();
        eng.execute("INSERT INTO depts VALUES (1, 'Eng'), (2, 'Sales'), (3, 'HR')")
            .unwrap();
        eng.execute(
            "INSERT INTO emps VALUES \
             (1, 1, 'Alice', 120), \
             (2, 1, 'Bob', 100), \
             (3, 2, 'Carol', 100), \
             (4, 2, 'Dave', 80), \
             (5, NULL, 'Eve', NULL)",
        )
        .unwrap();

        // LEFT JOIN + GROUP BY + HAVING + ORDER BY
        let r = eng
            .execute(
                "SELECT d.name, COUNT(e.id) AS cnt, SUM(e.salary) AS total_sal, \
                 STRING_AGG(e.name, ',') AS members \
                 FROM depts d LEFT JOIN emps e ON d.id = e.dept_id \
                 GROUP BY d.name \
                 HAVING COUNT(e.id) >= 1 \
                 ORDER BY total_sal DESC",
            )
            .unwrap();
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0], "Eng");
        assert_eq!(r.rows[0][1], "2");
        assert_eq!(r.rows[0][2], "220");
        assert_eq!(r.rows[1][0], "Sales");
        assert_eq!(r.rows[1][2], "180");

        // ORDER BY ASC puts NULL FIRST (SQL Server semantics!) + OFFSET/FETCH
        let r_ord = eng
            .execute(
                "SELECT name, salary FROM emps ORDER BY salary ASC, name ASC OFFSET 0 ROWS FETCH NEXT 3 ROWS ONLY",
            )
            .unwrap();
        assert_eq!(r_ord.rows.len(), 3);
        assert_eq!(r_ord.rows[0][0], "Eve");
        assert_eq!(r_ord.rows[0][1], "NULL");
        assert_eq!(r_ord.rows[1][0], "Dave");
        assert_eq!(r_ord.rows[2][0], "Bob");

        // TOP (2) WITH TIES includes tied salary=100 rows (Alice=120, Bob=100, Carol=100 => 3 rows)
        let r_ties = eng
            .execute("SELECT TOP (2) WITH TIES name, salary FROM emps ORDER BY salary DESC")
            .unwrap();
        assert_eq!(r_ties.rows.len(), 3);

        // ROLLUP
        let r_roll = eng
            .execute(
                "SELECT dept_id, SUM(salary) AS s FROM emps WHERE dept_id IS NOT NULL GROUP BY ROLLUP(dept_id)",
            )
            .unwrap();
        assert_eq!(r_roll.rows.len(), 3); // dept 1, dept 2, grand total NULL

        // Set ops: UNION, UNION ALL, INTERSECT, EXCEPT
        let r_u = eng
            .execute("SELECT 1 AS v UNION SELECT 2 UNION SELECT 1")
            .unwrap();
        assert_eq!(r_u.rows.len(), 2);
        let r_ua = eng
            .execute("SELECT 1 AS v UNION ALL SELECT 1")
            .unwrap();
        assert_eq!(r_ua.rows.len(), 2);
        let r_i = eng
            .execute("SELECT 1 AS v UNION SELECT 2 INTERSECT SELECT 2")
            .unwrap();
        assert_eq!(r_i.rows.len(), 2); // INTERSECT binds tighter than UNION: 1 U (2 ∩ 2) = {1,2}
        let r_e = eng
            .execute("SELECT 1 AS v UNION ALL SELECT 2 EXCEPT SELECT 2")
            .unwrap();
        assert_eq!(r_e.rows.len(), 1);
        assert_eq!(r_e.rows[0][0], "1");

        // CROSS APPLY with STRING_SPLIT
        let r_apply = eng
            .execute(
                "SELECT d.name, s.value AS tag \
                 FROM depts d \
                 CROSS APPLY STRING_SPLIT(d.name + ',core', ',') s \
                 WHERE d.id = 1",
            )
            .unwrap();
        assert_eq!(r_apply.rows.len(), 2);
        assert_eq!(r_apply.rows[0][1], "Eng");
        assert_eq!(r_apply.rows[1][1], "core");

        // SELECT ... INTO #temp
        eng.execute("SELECT id, name INTO #eng_emps FROM emps WHERE dept_id = 1")
            .unwrap();
        let r_tmp = eng.execute("SELECT COUNT(*) FROM #eng_emps").unwrap();
        assert_eq!(r_tmp.rows[0][0], "2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cte_recursive_cte_window_functions_for_json_and_for_xml() {
        let dir = temp_engine_dir("cte_win_json");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // Recursive CTE generating 1..5
        let r_rec = eng
            .execute(
                "WITH nums(n) AS ( \
                    SELECT 1 \
                    UNION ALL \
                    SELECT n + 1 FROM nums WHERE n < 5 \
                 ) \
                 SELECT n FROM nums ORDER BY n ASC",
            )
            .unwrap();
        assert_eq!(r_rec.rows.len(), 5);
        assert_eq!(r_rec.rows[4][0], "5");

        // Recursive CTE max recursion guard (100)
        let err_rec = eng.execute(
            "WITH inf(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM inf WHERE n < 500) SELECT * FROM inf",
        );
        assert!(matches!(err_rec, Err(CasError::Sql { number: 530, .. })));

        // Window functions
        eng.execute("CREATE TABLE sales (dept VARCHAR(20), rep VARCHAR(20), amt INT)")
            .unwrap();
        eng.execute(
            "INSERT INTO sales VALUES \
             ('A', 'r1', 100), ('A', 'r2', 200), ('A', 'r3', 200), \
             ('B', 'r4', 50), ('B', 'r5', 150)",
        )
        .unwrap();

        let r_win = eng
            .execute(
                "SELECT dept, rep, amt, \
                 ROW_NUMBER() OVER (PARTITION BY dept ORDER BY amt DESC, rep ASC) AS rn, \
                 RANK() OVER (PARTITION BY dept ORDER BY amt DESC) AS rnk, \
                 DENSE_RANK() OVER (PARTITION BY dept ORDER BY amt DESC) AS drnk, \
                 LAG(amt, 1, 0) OVER (PARTITION BY dept ORDER BY amt ASC, rep ASC) AS prev_amt, \
                 SUM(amt) OVER (PARTITION BY dept) AS dept_total \
                 FROM sales \
                 WHERE dept = 'A' \
                 ORDER BY amt DESC, rep ASC",
            )
            .unwrap();
        assert_eq!(r_win.rows.len(), 3);
        // r2 (200): rn=1, rnk=1, drnk=1, dept_total=500
        assert_eq!(r_win.rows[0][1], "r2");
        assert_eq!(r_win.rows[0][3], "1");
        assert_eq!(r_win.rows[0][4], "1");
        assert_eq!(r_win.rows[0][5], "1");
        assert_eq!(r_win.rows[0][7], "500");
        // r3 (200): rn=2, rnk=1, drnk=1
        assert_eq!(r_win.rows[1][1], "r3");
        assert_eq!(r_win.rows[1][3], "2");
        assert_eq!(r_win.rows[1][4], "1");
        assert_eq!(r_win.rows[1][5], "1");
        // r1 (100): rn=3, rnk=3, drnk=2
        assert_eq!(r_win.rows[2][1], "r1");
        assert_eq!(r_win.rows[2][3], "3");
        assert_eq!(r_win.rows[2][4], "3");
        assert_eq!(r_win.rows[2][5], "2");

        // FOR JSON PATH
        let r_json = eng
            .execute("SELECT dept, rep, amt FROM sales WHERE dept = 'B' ORDER BY amt ASC FOR JSON PATH")
            .unwrap();
        let parsed_json: serde_json::Value = serde_json::from_str(&r_json.rows[0][0]).unwrap();
        assert_eq!(parsed_json.as_array().unwrap().len(), 2);
        assert_eq!(parsed_json[0]["rep"], "r4");

        // FOR XML PATH('sale'), ROOT('sales')
        let r_xml = eng
            .execute("SELECT rep, amt FROM sales WHERE dept = 'B' ORDER BY amt ASC FOR XML PATH('sale'), ROOT('sales')")
            .unwrap();
        assert!(r_xml.rows[0][0].starts_with("<sales><sale><rep>r4</rep><amt>50</amt></sale>"));
        assert!(r_xml.rows[0][0].ends_with("</sales>"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_dml_constraints_identity_merge_truncate_and_index_seek() {
        let dir = temp_engine_dir("dml_constraints");
        let mut eng = Engine::open(dir.clone()).unwrap();

        eng.execute(
            "CREATE TABLE parents ( \
                id INT IDENTITY(10, 5) PRIMARY KEY, \
                code VARCHAR(20) NOT NULL UNIQUE, \
                val INT DEFAULT 100 CHECK (val >= 0) \
             )",
        )
        .unwrap();
        eng.execute(
            "CREATE TABLE children ( \
                cid INT PRIMARY KEY, \
                pid INT FOREIGN KEY REFERENCES parents(id) ON DELETE CASCADE \
             )",
        )
        .unwrap();

        // Insert using IDENTITY + DEFAULT + OUTPUT INSERTED.*
        let r_ins = eng
            .execute(
                "INSERT INTO parents (code) OUTPUT INSERTED.id, INSERTED.code, INSERTED.val VALUES ('P1'), ('P2')",
            )
            .unwrap();
        assert_eq!(r_ins.rows.len(), 2);
        assert_eq!(r_ins.rows[0], vec!["10", "P1", "100"]);
        assert_eq!(r_ins.rows[1], vec!["15", "P2", "100"]);

        // SCOPE_IDENTITY() and @@IDENTITY
        let r_id = eng
            .execute("SELECT SCOPE_IDENTITY(), @@IDENTITY")
            .unwrap();
        assert_eq!(r_id.rows[0], vec!["15", "15"]);

        // Explicit identity insert fails when IDENTITY_INSERT is OFF (error 544)
        let err_id = eng.execute("INSERT INTO parents (id, code, val) VALUES (99, 'P3', 50)");
        assert!(matches!(err_id, Err(CasError::Sql { number: 544, .. })));

        // Allowed when IDENTITY_INSERT ON
        eng.execute(
            "SET IDENTITY_INSERT parents ON; \
             INSERT INTO parents (id, code, val) VALUES (99, 'P3', 50); \
             SET IDENTITY_INSERT parents OFF;",
        )
        .unwrap();

        // Constraint enforcement: UNIQUE (2627), CHECK (547), NOT NULL (515), FK (547)
        assert!(matches!(
            eng.execute("INSERT INTO parents (code, val) VALUES ('P1', 10)"),
            Err(CasError::Sql { number: 2627, .. })
        ));
        assert!(matches!(
            eng.execute("INSERT INTO parents (code, val) VALUES ('P4', -5)"),
            Err(CasError::Sql { number: 547, .. })
        ));
        assert!(matches!(
            eng.execute("INSERT INTO parents (code, val) VALUES (NULL, 10)"),
            Err(CasError::Sql { number: 515, .. })
        ));
        assert!(matches!(
            eng.execute("INSERT INTO children VALUES (1, 999)"),
            Err(CasError::Sql { number: 547, .. })
        ));

        // Valid FK insert + ON DELETE CASCADE
        eng.execute("INSERT INTO children VALUES (1, 10), (2, 15)")
            .unwrap();
        eng.execute("DELETE FROM parents WHERE id = 10").unwrap();
        let r_ch = eng.execute("SELECT cid FROM children").unwrap();
        assert_eq!(r_ch.rows, vec![vec!["2"]]);

        // CREATE INDEX over existing rows + Index Seek lookup
        eng.execute("CREATE INDEX IX_parents_code ON parents (code)")
            .unwrap();
        let r_seek = eng
            .execute("SELECT id, val FROM parents WHERE code = 'P2'")
            .unwrap();
        assert_eq!(r_seek.rows, vec![vec!["15", "100"]]);

        // UPDATE with += and OUTPUT DELETED/INSERTED
        let r_upd = eng
            .execute(
                "UPDATE parents SET val += 25 OUTPUT DELETED.val, INSERTED.val WHERE code = 'P2'",
            )
            .unwrap();
        assert_eq!(r_upd.rows, vec![vec!["100", "125"]]);

        // MERGE (matched update + not matched insert)
        eng.execute("CREATE TABLE staging (code VARCHAR(20), val INT)")
            .unwrap();
        eng.execute("INSERT INTO staging VALUES ('P2', 300), ('P_NEW', 77)")
            .unwrap();
        eng.execute(
            "MERGE INTO parents AS t \
             USING staging AS s ON t.code = s.code \
             WHEN MATCHED THEN UPDATE SET val = s.val \
             WHEN NOT MATCHED THEN INSERT (code, val) VALUES (s.code, s.val);",
        )
        .unwrap();
        let r_m = eng
            .execute("SELECT code, val FROM parents WHERE code IN ('P2', 'P_NEW') ORDER BY code ASC")
            .unwrap();
        assert_eq!(r_m.rows, vec![vec!["P2", "300"], vec!["P_NEW", "77"]]);

        // TRUNCATE TABLE on staging
        eng.execute("TRUNCATE TABLE staging").unwrap();
        let r_t = eng.execute("SELECT COUNT(*) FROM staging").unwrap();
        assert_eq!(r_t.rows[0][0], "0");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// json e vector(n) sao tipos nativos no motor: a coluna sai tipada (a rede decide 0xF4/0xF5 ou texto) e o
    /// valor de vector e binario, inclusive para linhas gravadas como texto antes do tipo nativo.
    #[test]
    fn test_json_vector_native_types_end_to_end() {
        let dir = temp_engine_dir("json_vector");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE nv (id INT PRIMARY KEY, j json NULL, v vector(3) NULL)").unwrap();
        eng.execute("INSERT INTO nv VALUES (1, '{\"a\":1}', '[1.0,2.5,-3.25]'), (2, NULL, NULL)").unwrap();
        // linha no formato antigo (vector como texto), gravada direto no storage
        {
            let mut cat = eng.catalog.lock().unwrap();
            let sk = cat.storage_key_for("master", "dbo", "nv").unwrap();
            let old = br#"[{"I32":3},{"String":"[7]"},{"String":"[1.0000000e-001,0.0000000e+000,2.0000000e+000]"}]"#;
            cat.storage().insert_row(&sk, old.to_vec()).unwrap();
        }

        let r = eng.execute("SELECT j, v FROM nv ORDER BY id").unwrap();
        let rs = &r.result_sets[0];
        assert_eq!(rs.columns[0].sql_type, SqlType::Json);
        assert_eq!(rs.columns[1].sql_type, SqlType::Vector { dims: 3 });
        assert_eq!(rs.rows[0], vec![SqlValue::String("{\"a\":1}".into()), SqlValue::Vector(vec![1.0, 2.5, -3.25])]);
        assert_eq!(rs.rows[1], vec![SqlValue::Null, SqlValue::Null]);
        assert_eq!(rs.rows[2][1], SqlValue::Vector(vec![0.1, 0.0, 2.0]));
        // texto no formato do SQL Server, tamanho binario e distancia exata
        let r = eng
            .execute("SELECT CAST(v AS varchar(max)), DATALENGTH(v), VECTOR_DISTANCE('cosine', v, v), VECTOR_DISTANCE('euclidean', v, '[1,2.5,0.75]') FROM nv WHERE id = 1")
            .unwrap();
        assert_eq!(r.rows[0], vec!["[1.0000000e+000,2.5000000e+000,-3.2500000e+000]", "20", "0", "4"]);
        // validacao na escrita
        assert!(matches!(eng.execute("INSERT INTO nv VALUES (9, NULL, '[1,2]')"), Err(CasError::Sql { number: 42204, .. })));
        assert!(matches!(eng.execute("INSERT INTO nv VALUES (9, NULL, 'x')"), Err(CasError::Sql { number: 13670, .. })));
        assert!(matches!(eng.execute("INSERT INTO nv VALUES (9, 'x', NULL)"), Err(CasError::Sql { number: 13609, .. })));
        // variavel declarada como json/vector mantem o tipo no SELECT, mesmo com valor texto ou NULL
        let r = eng.execute("DECLARE @j json = '[1]', @v vector(2), @s varchar(10) = 'a'; SELECT @j, @v, @s").unwrap();
        let cols = &r.result_sets[0].columns;
        assert_eq!((&cols[0].sql_type, &cols[1].sql_type), (&SqlType::Json, &SqlType::Vector { dims: 2 }));
        assert!(matches!(cols[2].sql_type, SqlType::NVarChar { .. } | SqlType::VarChar { .. }), "{:?}", cols[2].sql_type);
        // catalogo como o SQL Server 2025
        let r = eng
            .execute("SELECT name, system_type_id, user_type_id, max_length FROM sys.columns WHERE object_id = OBJECT_ID('dbo.nv') AND name <> 'id' ORDER BY column_id")
            .unwrap();
        assert_eq!(r.rows, vec![vec!["j", "244", "244", "-1"], vec!["v", "165", "255", "20"]]);
        let r = eng.execute("SELECT name, system_type_id, user_type_id, max_length FROM sys.types WHERE name IN ('json', 'vector')").unwrap();
        assert_eq!(r.rows, vec![vec!["json", "244", "244", "-1"], vec!["vector", "165", "255", "8000"]]);
        drop(eng);

        // reabre: o vector gravado volta bit a bit
        let mut eng = Engine::open(dir.clone()).unwrap();
        let r = eng.execute("SELECT v FROM nv WHERE id = 1").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0], SqlValue::Vector(vec![1.0, 2.5, -3.25]));
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn test_wal_relocate_reopen() {
        use cassql_storage::PAGE_SIZE;

        let dir = temp_engine_dir("relocate");
        let db_path = dir.join("casdata.db");
        let wal_path = dir.join("caswal.log");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute(
            "CREATE TABLE g1(id INT PRIMARY KEY, v VARCHAR(7000)); \
             CREATE UNIQUE INDEX ux_g1 ON g1(id); \
             INSERT g1 VALUES (1,'a'),(2,REPLICATE('b',5900)),(3,REPLICATE('c',3900))",
        ).unwrap();
        eng.catalog.lock().unwrap().storage().checkpoint().unwrap();
        let initial = std::fs::read(&db_path).unwrap();
        // Outra transação aberta impede o checkpoint automático após o COMMIT.
        let mut other = eng.new_session();
        eng.execute_in_session_strict(&mut other, "BEGIN TRAN").unwrap();
        eng.execute(
            "BEGIN TRAN; UPDATE g1 SET v='aa' WHERE id=1; \
             UPDATE g1 SET v=REPLICATE('d',3000) WHERE id=1; \
             UPDATE g1 SET v=REPLICATE('e',5500) WHERE id=1; \
             UPDATE g1 SET v=REPLICATE('f',5400) WHERE id=1",
        ).unwrap();
        eng.wal.lock().unwrap().flush().unwrap();
        let pending = std::fs::read(&wal_path).unwrap();
        let records = eng.wal.lock().unwrap().read_all().unwrap();
        let moves: Vec<_> = records.iter().filter_map(|rec| match rec.rtype {
            WalRecordType::Relocate { from_page_id, from_slot_id, to_page_id, to_slot_id, .. } =>
                Some((RowId::new(from_page_id, from_slot_id), RowId::new(to_page_id, to_slot_id))),
            _ => None,
        }).collect();
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0].1, moves[1].0);
        eng.execute("COMMIT").unwrap();
        let committed = std::fs::read(&wal_path).unwrap();
        let final_pages = std::fs::read(&db_path).unwrap();
        drop(eng);

        for (wal, expected, expected_rid) in [
            (&pending, "1", moves[0].0),
            (&committed, "5400", moves[1].1),
        ] {
            for (keep_origin, keep_destination) in [(false, true), (true, false), (true, true), (false, false)] {
                let mut pages = final_pages.clone();
                if keep_origin {
                    let offset = moves[0].0.page_id as usize * PAGE_SIZE;
                    pages[offset..offset + PAGE_SIZE].copy_from_slice(&initial[offset..offset + PAGE_SIZE]);
                }
                if !keep_destination {
                    let pid = moves[1].1.page_id;
                    let offset = pid as usize * PAGE_SIZE;
                    pages[offset..offset + PAGE_SIZE].copy_from_slice(&cassql_storage::Page::new(pid).data);
                }
                std::fs::write(&db_path, pages).unwrap();
                for _ in 0..2 {
                    std::fs::write(&wal_path, wal).unwrap();
                    std::fs::write(dir.join("indexes.dirty"), []).unwrap();
                    let mut reopened = Engine::open(dir.clone()).unwrap();
                    let rows = reopened.execute("SELECT id,LEN(v) FROM g1 ORDER BY id").unwrap().rows;
                    assert_eq!(rows, vec![vec!["1", expected], vec!["2", "5900"], vec!["3", "3900"]]);
                    let cat = reopened.catalog.lock().unwrap();
                    let sk = cat.storage_key_for("master", "dbo", "g1").unwrap();
                    let hits = cat.storage_ref().index_seek(&format!("{sk}::ux_g1"), &[SqlValue::I32(1)]).unwrap();
                    assert_eq!(hits, vec![expected_rid]);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_real_acid_rollback_savepoint_undo_and_wal_recovery() {
        let dir = temp_engine_dir("acid_wal");
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            eng.execute("CREATE TABLE accounts (id INT PRIMARY KEY, bal INT)")
                .unwrap();
            eng.execute("INSERT INTO accounts VALUES (1, 500), (2, 300)")
                .unwrap();

            // Full ROLLBACK reverts INSERT, UPDATE, and DELETE on disk!
            eng.execute("BEGIN TRAN").unwrap();
            eng.execute("UPDATE accounts SET bal = 999 WHERE id = 1")
                .unwrap();
            eng.execute("DELETE FROM accounts WHERE id = 2").unwrap();
            eng.execute("INSERT INTO accounts VALUES (3, 100)")
                .unwrap();
            let tc = eng.execute("SELECT @@TRANCOUNT").unwrap();
            assert_eq!(tc.rows[0][0], "1");
            eng.execute("ROLLBACK").unwrap();

            let after_rb = eng
                .execute("SELECT id, bal FROM accounts ORDER BY id ASC")
                .unwrap();
            assert_eq!(after_rb.rows, vec![vec!["1", "500"], vec!["2", "300"]]);

            // SAVE TRAN + ROLLBACK TRAN sp reverts ONLY post-savepoint changes!
            eng.execute("BEGIN TRAN").unwrap();
            eng.execute("UPDATE accounts SET bal = 600 WHERE id = 1")
                .unwrap();
            eng.execute("SAVE TRAN sp1").unwrap();
            eng.execute("UPDATE accounts SET bal = 0 WHERE id = 1")
                .unwrap();
            eng.execute("INSERT INTO accounts VALUES (99, 1)")
                .unwrap();
            eng.execute("ROLLBACK TRAN sp1").unwrap();
            eng.execute("COMMIT").unwrap();

            let after_sp = eng
                .execute("SELECT id, bal FROM accounts ORDER BY id ASC")
                .unwrap();
            assert_eq!(after_sp.rows, vec![vec!["1", "600"], vec!["2", "300"]]);
        }

        // Simulate crash: append an uncommitted INSERT directly into storage + WAL (no Commit record!)
        {
            let mut cat = CatalogManager::open(dir.clone()).unwrap();
            let mut wal = WalManager::open(dir.join("caswal.log")).unwrap();
            let sk = cat.storage_key_for("master", "dbo", "accounts").unwrap();
            let uncommitted_row = serde_json::to_vec(&vec![SqlValue::I32(777), SqlValue::I32(1)]).unwrap();
            cat.storage().insert_row(&sk, uncommitted_row.clone()).unwrap();
            wal.append(9999, WalRecordType::Begin).unwrap();
            wal.append(
                9999,
                WalRecordType::Insert {
                    table: sk,
                    data: uncommitted_row,
                },
            )
            .unwrap();
            wal.flush().unwrap();
        }

        // Reopen Engine -> WAL crash recovery MUST undo uncommitted row 777!
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            let r = eng
                .execute("SELECT id, bal FROM accounts ORDER BY id ASC")
                .unwrap();
            assert_eq!(r.rows, vec![vec!["1", "600"], vec!["2", "300"]]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stored_procedures_output_params_try_catch_udfs_sequences_and_triggers() {
        let dir = temp_engine_dir("proc_triggers");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // Stored procedure with input, default, OUTPUT param, WHILE loop, and RETURN status
        eng.execute(
            "CREATE PROCEDURE dbo.usp_SumRange @n INT, @mult INT = 1, @total INT OUTPUT AS \
             BEGIN \
                DECLARE @i INT = 1; \
                SET @total = 0; \
                WHILE @i <= @n \
                BEGIN \
                    SET @total += @i * @mult; \
                    SET @i += 1; \
                END \
                RETURN 42; \
             END",
        )
        .unwrap();

        let r_proc = eng
            .execute(
                "DECLARE @res INT, @rc INT; \
                 EXEC @rc = dbo.usp_SumRange @n = 5, @mult = 2, @total = @res OUTPUT; \
                 SELECT @res AS total, @rc AS ret_code;",
            )
            .unwrap();
        assert_eq!(r_proc.rows[0], vec!["30", "42"]);

        // TRY / CATCH with ERROR_NUMBER() and ERROR_MESSAGE()
        let r_try = eng
            .execute(
                "DECLARE @err_num INT, @err_msg VARCHAR(200); \
                 BEGIN TRY \
                    THROW 51000, 'Boom happened', 1; \
                 END TRY \
                 BEGIN CATCH \
                    SET @err_num = ERROR_NUMBER(); \
                    SET @err_msg = ERROR_MESSAGE(); \
                 END CATCH; \
                 SELECT @err_num, @err_msg;",
            )
            .unwrap();
        assert_eq!(r_try.rows[0], vec!["51000", "Boom happened"]);

        // Scalar UDF + Inline TVF + Sequence NEXT VALUE FOR
        eng.execute(
            "CREATE FUNCTION dbo.fn_Double(@x INT) RETURNS INT AS BEGIN RETURN @x * 2; END",
        )
        .unwrap();
        eng.execute("CREATE SEQUENCE dbo.OrderSeq START WITH 100 INCREMENT BY 10")
            .unwrap();
        let r_udf = eng
            .execute("SELECT dbo.fn_Double(21) AS d, NEXT VALUE FOR dbo.OrderSeq AS s1, NEXT VALUE FOR dbo.OrderSeq AS s2")
            .unwrap();
        assert_eq!(r_udf.rows[0], vec!["42", "100", "110"]);

        // Triggers firing on INSERT, UPDATE, DELETE
        eng.execute("CREATE TABLE items (id INT PRIMARY KEY, name VARCHAR(50))")
            .unwrap();
        eng.execute("CREATE TABLE audit_log (action VARCHAR(20), item_id INT, item_name VARCHAR(50))")
            .unwrap();
        eng.execute(
            "CREATE TRIGGER dbo.trg_items_ins ON dbo.items AFTER INSERT AS \
             BEGIN \
                INSERT INTO audit_log (action, item_id, item_name) \
                SELECT 'INS', id, name FROM inserted; \
             END",
        )
        .unwrap();
        eng.execute(
            "CREATE TRIGGER dbo.trg_items_upd ON dbo.items AFTER UPDATE AS \
             BEGIN \
                INSERT INTO audit_log (action, item_id, item_name) \
                SELECT 'UPD', id, name FROM inserted; \
             END",
        )
        .unwrap();
        eng.execute(
            "CREATE TRIGGER dbo.trg_items_del ON dbo.items AFTER DELETE AS \
             BEGIN \
                INSERT INTO audit_log (action, item_id, item_name) \
                SELECT 'DEL', id, name FROM deleted; \
             END",
        )
        .unwrap();

        eng.execute("INSERT INTO items VALUES (1, 'Widget')").unwrap();
        eng.execute("UPDATE items SET name = 'SuperWidget' WHERE id = 1")
            .unwrap();
        eng.execute("DELETE FROM items WHERE id = 1").unwrap();

        let r_aud = eng
            .execute("SELECT action, item_id, item_name FROM audit_log")
            .unwrap();
        assert_eq!(
            r_aud.rows,
            vec![
                vec!["INS", "1", "Widget"],
                vec!["UPD", "1", "SuperWidget"],
                vec!["DEL", "1", "SuperWidget"],
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_system_views_dmvs_dbcc_checkdb_backup_and_restore_sql() {
        let dir = temp_engine_dir("sys_backup");
        let bak_path = dir.join("appdb_full.bak");
        let mut eng = Engine::open(dir.clone()).unwrap();

        eng.execute("CREATE DATABASE AppDB").unwrap();
        eng.execute("USE AppDB").unwrap();
        eng.execute("CREATE TABLE products (id INT PRIMARY KEY, title VARCHAR(100))")
            .unwrap();
        eng.execute("INSERT INTO products VALUES (1, 'Keyboard'), (2, 'Mouse')")
            .unwrap();
        eng.execute("CREATE VIEW v_products AS SELECT id, title FROM products")
            .unwrap();

        // System catalog views & INFORMATION_SCHEMA
        let r_st = eng
            .execute("SELECT name FROM sys.tables WHERE name = 'products'")
            .unwrap();
        assert_eq!(r_st.rows, vec![vec!["products"]]);

        let r_sc = eng
            .execute("SELECT name FROM sys.columns ORDER BY column_id ASC")
            .unwrap();
        assert_eq!(r_sc.rows, vec![vec!["id"], vec!["title"]]);

        let r_is = eng
            .execute("SELECT TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES ORDER BY TABLE_NAME ASC")
            .unwrap();
        assert_eq!(
            r_is.rows,
            vec![
                vec!["products", "BASE TABLE"],
                vec!["v_products", "VIEW"],
            ]
        );

        // Live DMVs
        let r_dmv = eng.execute("SELECT session_id, login_name FROM sys.dm_exec_sessions").unwrap();
        assert!(!r_dmv.rows.is_empty());

        // DBCC CHECKDB
        let r_chk = eng.execute("DBCC CHECKDB").unwrap();
        assert_eq!(r_chk.rows.len(), 1);
        assert_eq!(r_chk.rows[0].last().unwrap(), "OK");

        // BACKUP DATABASE -> RESTORE HEADERONLY / FILELISTONLY / LABELONLY / VERIFYONLY -> DROP -> RESTORE DATABASE!
        let bak_str = bak_path.to_string_lossy().replace('\'', "''");
        eng.execute(&format!(
            "BACKUP DATABASE AppDB TO DISK = '{}' WITH COMPRESSION, CHECKSUM, INIT",
            bak_str
        ))
        .unwrap();
        assert!(bak_path.exists());

        let r_hdr = eng
            .execute(&format!("RESTORE HEADERONLY FROM DISK = '{}'", bak_str))
            .unwrap();
        assert_eq!(r_hdr.rows.len(), 1);
        // BAK: HEADERONLY now has SQL Server's column layout (DatabaseName is the 10th column)
        let db_col = r_hdr.columns.iter().position(|c| c == "DatabaseName").unwrap();
        assert_eq!(r_hdr.rows[0][db_col], "AppDB");

        let r_fl = eng
            .execute(&format!("RESTORE FILELISTONLY FROM DISK = '{}'", bak_str))
            .unwrap();
        assert!(!r_fl.rows.is_empty());

        let r_lbl = eng
            .execute(&format!("RESTORE LABELONLY FROM DISK = '{}'", bak_str))
            .unwrap();
        assert_eq!(r_lbl.rows.len(), 1);

        // BAK: VERIFYONLY returns no result set (like SQL Server), only the "is valid" message
        let r_ver = eng
            .execute(&format!("RESTORE VERIFYONLY FROM DISK = '{}'", bak_str))
            .unwrap();
        assert!(r_ver.result_sets.is_empty());
        assert!(r_ver.info_messages.iter().any(|m| m.contains("is valid")));

        // Mutate and drop database, then restore from .bak and verify original rows are back!
        eng.execute("USE master").unwrap();
        eng.execute("DROP DATABASE AppDB").unwrap();
        eng.execute(&format!(
            "RESTORE DATABASE AppDB FROM DISK = '{}' WITH REPLACE",
            bak_str
        ))
        .unwrap();
        eng.execute("USE AppDB").unwrap();
        let r_restored = eng
            .execute("SELECT id, title FROM v_products ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            r_restored.rows,
            vec![vec!["1", "Keyboard"], vec!["2", "Mouse"]]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_concurrent_multi_session_and_rpc_sp_executesql_prepare() {
        let dir = temp_engine_dir("multi_sess_rpc");
        let eng = Arc::new(Engine::open(dir.clone()).unwrap());

        let mut s1 = eng.new_session();
        eng.execute_in_session(
            &mut s1,
            "CREATE TABLE kv (k INT PRIMARY KEY, v VARCHAR(50))",
        )
        .unwrap();

        // sp_executesql via execute_rpc with OUTPUT parameter
        let rpc_res = eng
            .execute_rpc(
                &mut s1,
                "sp_executesql",
                &[
                    (
                        Some("@statement".into()),
                        SqlValue::String("SET @out_v = @in_v * 10; SELECT @out_v AS ans".into()),
                        false,
                    ),
                    (
                        Some("@params".into()),
                        SqlValue::String("@in_v INT, @out_v INT OUTPUT".into()),
                        false,
                    ),
                    (Some("@in_v".into()), SqlValue::I32(7), false),
                    (Some("@out_v".into()), SqlValue::Null, true),
                ],
            )
            .unwrap();
        assert_eq!(rpc_res.rows[0][0], "70");
        assert_eq!(rpc_res.output_params[0].1, SqlValue::I32(70));

        // sp_prepare / sp_execute / sp_unprepare
        let prep = eng
            .execute_rpc(
                &mut s1,
                "sp_prepare",
                &[
                    (Some("@handle".into()), SqlValue::Null, true),
                    (Some("@params".into()), SqlValue::String("@x INT".into()), false),
                    (
                        Some("@stmt".into()),
                        SqlValue::String("SELECT @x + 1 AS res".into()),
                        false,
                    ),
                ],
            )
            .unwrap();
        let handle = prep.output_params[0].1.clone();
        let ex = eng
            .execute_rpc(
                &mut s1,
                "sp_execute",
                &[(None, handle.clone(), false), (Some("@x".into()), SqlValue::I32(99), false)],
            )
            .unwrap();
        assert_eq!(ex.rows[0][0], "100");
        eng.execute_rpc(&mut s1, "sp_unprepare", &[(None, handle, false)])
            .unwrap();

        // Concurrent sessions on two threads writing disjoint keys
        let eng_a = Arc::clone(&eng);
        let eng_b = Arc::clone(&eng);
        let t1 = std::thread::spawn(move || {
            let mut sess = eng_a.new_session();
            for i in 1..=10 {
                eng_a
                    .execute_in_session(&mut sess, &format!("INSERT INTO kv VALUES ({}, 'a')", i))
                    .unwrap();
            }
            eng_a.close_session(&mut sess);
        });
        let t2 = std::thread::spawn(move || {
            let mut sess = eng_b.new_session();
            for i in 11..=20 {
                eng_b
                    .execute_in_session(&mut sess, &format!("INSERT INTO kv VALUES ({}, 'b')", i))
                    .unwrap();
            }
            eng_b.close_session(&mut sess);
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let cnt = eng
            .execute_in_session(&mut s1, "SELECT COUNT(*) FROM kv")
            .unwrap();
        assert_eq!(cnt.rows[0][0], "20");
        eng.close_session(&mut s1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_dml_from_join_subqueries_tvf_synonyms_security_sprocs_and_xact_abort() {
        let dir = temp_engine_dir("adv_sql");
        let mut eng = Engine::open(dir.clone()).unwrap();

        eng.execute("CREATE TABLE prices (id INT PRIMARY KEY, price INT)")
            .unwrap();
        eng.execute("CREATE TABLE deltas (id INT PRIMARY KEY, bump INT, remove_flag INT)")
            .unwrap();
        eng.execute("INSERT INTO prices VALUES (1, 100), (2, 200), (3, 300)")
            .unwrap();
        eng.execute("INSERT INTO deltas VALUES (1, 50, 0), (3, 0, 1)")
            .unwrap();

        // UPDATE ... FROM ... JOIN
        eng.execute(
            "UPDATE p SET price = p.price + d.bump \
             FROM prices p INNER JOIN deltas d ON p.id = d.id \
             WHERE d.remove_flag = 0",
        )
        .unwrap();
        let r_u = eng
            .execute("SELECT price FROM prices WHERE id = 1")
            .unwrap();
        assert_eq!(r_u.rows[0][0], "150");

        // DELETE ... FROM ... JOIN
        eng.execute(
            "DELETE p FROM prices p INNER JOIN deltas d ON p.id = d.id WHERE d.remove_flag = 1",
        )
        .unwrap();
        let r_d = eng
            .execute("SELECT id FROM prices ORDER BY id ASC")
            .unwrap();
        assert_eq!(r_d.rows, vec![vec!["1"], vec!["2"]]);

        // Correlated EXISTS, IN (subquery), scalar subquery, ALL/ANY
        let r_sub = eng
            .execute(
                "SELECT id, (SELECT MAX(price) FROM prices) AS max_p \
                 FROM prices p \
                 WHERE EXISTS (SELECT 1 FROM deltas d WHERE d.id = p.id) \
                 AND p.price < ALL (SELECT 500)",
            )
            .unwrap();
        assert_eq!(r_sub.rows, vec![vec!["1", "200"]]);

        // Inline Table-Valued Function + Synonym
        eng.execute(
            "CREATE FUNCTION dbo.fn_HighPrices(@min_p INT) RETURNS TABLE AS \
             RETURN (SELECT id, price FROM prices WHERE price >= @min_p)",
        )
        .unwrap();
        let r_tvf = eng
            .execute("SELECT id, price FROM dbo.fn_HighPrices(160)")
            .unwrap();
        assert_eq!(r_tvf.rows, vec![vec!["2", "200"]]);

        eng.execute("CREATE SYNONYM dbo.syn_prices FOR dbo.prices")
            .unwrap();
        let r_syn = eng.execute("SELECT COUNT(*) FROM dbo.syn_prices").unwrap();
        assert_eq!(r_syn.rows[0][0], "2");

        // Security DDL + sys.server_principals / sys.database_principals
        eng.execute("CREATE LOGIN app_user WITH PASSWORD = 'StrongPassword123!'")
            .unwrap();
        eng.execute("CREATE USER app_user FOR LOGIN app_user")
            .unwrap();
        eng.execute("CREATE ROLE readers").unwrap();
        eng.execute("ALTER ROLE readers ADD MEMBER app_user")
            .unwrap();
        eng.execute("GRANT SELECT ON dbo.prices TO readers").unwrap();
        let r_sp = eng
            .execute("SELECT name FROM sys.server_principals WHERE name = 'app_user'")
            .unwrap();
        assert_eq!(r_sp.rows, vec![vec!["app_user"]]);
        let r_dp = eng
            .execute("SELECT name FROM sys.database_principals WHERE name = 'readers'")
            .unwrap();
        assert_eq!(r_dp.rows, vec![vec!["readers"]]);

        // System sprocs: sp_configure, sp_help, sp_helpdb, sp_helpindex, sp_helptext, sp_spaceused, sp_who, sp_getapplock/release
        assert!(!eng.execute("EXEC sp_configure").unwrap().rows.is_empty());
        assert!(!eng.execute("EXEC sp_help 'prices'").unwrap().result_sets.is_empty());
        assert!(!eng.execute("EXEC sp_helpdb").unwrap().rows.is_empty());
        assert!(!eng.execute("EXEC sp_helpindex 'prices'").unwrap().rows.is_empty());
        assert!(!eng.execute("EXEC sp_spaceused 'prices'").unwrap().rows.is_empty());
        assert!(!eng.execute("EXEC sp_who").unwrap().rows.is_empty());
        let lk = eng
            .execute("DECLARE @r INT; EXEC @r = sp_getapplock @Resource = 'job_lock', @LockMode = 'Exclusive'; SELECT @r;")
            .unwrap();
        assert_eq!(lk.rows[0][0], "0");
        let ulk = eng
            .execute("DECLARE @r INT; EXEC @r = sp_releaseapplock @Resource = 'job_lock'; SELECT @r;")
            .unwrap();
        assert_eq!(ulk.rows[0][0], "0");

        // Nested BEGIN TRAN / COMMIT + SET XACT_ABORT ON rollback on error
        eng.execute("BEGIN TRAN; BEGIN TRAN;").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "2");
        eng.execute("COMMIT").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "1");
        eng.execute("COMMIT").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "0");

        eng.execute("SET XACT_ABORT ON").unwrap();
        eng.execute("BEGIN TRAN").unwrap();
        eng.execute("INSERT INTO prices VALUES (10, 999)").unwrap();
        // Trigger PK violation -> XACT_ABORT ON auto-rolls back entire txn including row 10!
        assert!(eng.execute("INSERT INTO prices VALUES (1, 1)").is_err());
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "0");
        assert_eq!(
            eng.execute("SELECT COUNT(*) FROM prices WHERE id = 10")
                .unwrap()
                .rows[0][0],
            "0"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ssms_connection_probes_and_system_views() {
        let dir = temp_engine_dir("ssms_probes");
        let mut eng = Engine::open(dir.clone()).unwrap();

        let r = eng
            .execute(
                "SELECT @@MICROSOFTVERSION AS mv,
                        SERVERPROPERTY('EngineEdition') AS ee,
                        SERVERPROPERTY('ResourceVersion') AS rv,
                        SERVERPROPERTY('ProductMajorVersion') AS pmv,
                        SERVERPROPERTY('IsClustered') AS ic,
                        IS_SRVROLEMEMBER('sysadmin') AS is_sa,
                        IS_MEMBER('db_owner') AS is_dbo,
                        HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DATABASE') AS has_perm,
                        HAS_DBACCESS('master') AS has_db,
                        ORIGINAL_LOGIN() AS orig_login,
                        COLLATIONPROPERTY('SQL_Latin1_General_CP1_CI_AS', 'CodePage') AS cp,
                        CONNECTIONPROPERTY('net_transport') AS transport",
            )
            .unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], "285213672"); // (17 << 24) | 1000
        assert_eq!(r.rows[0][1], "3");
        assert_eq!(r.rows[0][2], "17.00.1000");
        assert_eq!(r.rows[0][3], "17");
        assert_eq!(r.rows[0][4], "0");
        assert_eq!(r.rows[0][5], "1");
        assert_eq!(r.rows[0][6], "1");
        assert_eq!(r.rows[0][7], "1");
        assert_eq!(r.rows[0][8], "1");
        assert_eq!(r.rows[0][9], "sa");
        assert_eq!(r.rows[0][10], "1252");
        assert_eq!(r.rows[0][11], "TCP");

        let cfg = eng.execute("SELECT name, value_in_use FROM sys.configurations").unwrap();
        assert!(!cfg.rows.is_empty());

        let sys_info = eng.execute("SELECT cpu_count, physical_memory_kb FROM sys.dm_os_sys_info").unwrap();
        assert_eq!(sys_info.rows.len(), 1);

        let host_info = eng.execute("SELECT host_platform, host_architecture FROM sys.dm_os_host_info").unwrap();
        assert_eq!(host_info.rows.len(), 1);

        let mfiles = eng.execute("SELECT database_id, type_desc, name FROM sys.master_files").unwrap();
        assert!(mfiles.rows.len() >= 8);

        let dfiles = eng.execute("SELECT file_id, type_desc, name FROM sys.database_files").unwrap();
        assert_eq!(dfiles.rows.len(), 2);

        let logins = eng.execute("SELECT name, sysadmin FROM sys.syslogins").unwrap();
        assert!(logins.rows.iter().any(|row| row[0].eq_ignore_ascii_case("sa") && row[1] == "1"));

        // Exact Microsoft.SqlServer.ConnectionInfo / SSMS version & type-cast probe
        let smo = eng
            .execute(
                "SELECT CAST(SERVERPROPERTY(N'Servername') AS sysname) AS [Server_Name],
                        CAST(NULL AS int) AS [Server_ServerType],
                        CAST(0x0001 AS int) AS [Server_Status],
                        0 AS [Server_IsContainedAuthentication],
                        (@@MICROSOFTVERSION / 0x1000000) & 0xff AS [VersionMajor],
                        (@@MICROSOFTVERSION / 0x10000) & 0xff AS [VersionMinor],
                        @@MICROSOFTVERSION & 0xffff AS [BuildNumber],
                        CAST(SERVERPROPERTY('IsSingleUser') AS bit) AS [IsSingleUser],
                        CAST(SERVERPROPERTY(N'EngineEdition') AS int) AS [EngineEdition]",
            )
            .unwrap();
        assert_eq!(smo.typed_columns[0].sql_type, SqlType::NVarChar { max: Some(128) });
        assert_eq!(smo.typed_columns[1].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[2].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[3].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[4].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[5].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[6].sql_type, SqlType::Int);
        assert_eq!(smo.typed_columns[7].sql_type, SqlType::Bit);
        assert_eq!(smo.typed_columns[8].sql_type, SqlType::Int);
        assert_eq!(smo.typed_rows[0][1], SqlValue::Null);
        assert_eq!(smo.typed_rows[0][2], SqlValue::I32(1));
        assert_eq!(smo.typed_rows[0][3], SqlValue::I32(0));
        assert_eq!(smo.typed_rows[0][4], SqlValue::I32(17));
        assert_eq!(smo.typed_rows[0][5], SqlValue::I32(0));
        assert_eq!(smo.typed_rows[0][6], SqlValue::I32(1000));
        assert_eq!(smo.typed_rows[0][7], SqlValue::Bool(false));
        assert_eq!(smo.typed_rows[0][8], SqlValue::I32(3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ssms_dac_dm_exec_connections_sessions_requests_typed() {
        let dir = temp_engine_dir("ssms_dmv_typed");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // Exact SSMS DAC check joining sys.dm_exec_connections with sys.endpoints on endpoint_id
        let dac = eng
            .execute(
                "SELECT dmc.session_id, dmc.endpoint_id, e.name, e.is_admin_endpoint \
                 FROM sys.dm_exec_connections AS dmc \
                 INNER JOIN sys.endpoints AS e ON e.endpoint_id = dmc.endpoint_id \
                 WHERE dmc.session_id = @@SPID",
            )
            .unwrap();
        assert_eq!(dac.rows.len(), 1);
        assert_eq!(dac.typed_columns[0].sql_type, SqlType::Int);
        assert_eq!(dac.typed_columns[1].sql_type, SqlType::Int);
        assert_eq!(dac.typed_rows[0][0], SqlValue::I32(51));
        assert_eq!(dac.typed_rows[0][1], SqlValue::I32(4));
        assert_eq!(dac.typed_rows[0][2], SqlValue::String("TSQL Default TCP".into()));
        assert_eq!(dac.typed_rows[0][3], SqlValue::Bool(false));

        // Verify full typed sys.dm_exec_connections columns
        let conns = eng
            .execute(
                "SELECT session_id, most_recent_session_id, connect_time, net_transport, \
                 protocol_type, protocol_version, endpoint_id, encrypt_option, auth_scheme, \
                 node_affinity, net_packet_size, client_net_address, local_tcp_port, connection_id \
                 FROM sys.dm_exec_connections WHERE session_id = @@SPID",
            )
            .unwrap();
        assert_eq!(conns.rows.len(), 1);
        assert_eq!(conns.typed_columns[2].sql_type, SqlType::DateTime);
        assert_eq!(conns.typed_columns[5].sql_type, SqlType::Int);
        assert_eq!(conns.typed_columns[9].sql_type, SqlType::SmallInt);
        assert_eq!(conns.typed_columns[13].sql_type, SqlType::UniqueIdentifier);
        assert_eq!(conns.typed_rows[0][3], SqlValue::String("TCP".into()));
        assert_eq!(conns.typed_rows[0][4], SqlValue::String("TSQL".into()));
        assert_eq!(conns.typed_rows[0][5], SqlValue::I32(0x7400_0004));
        assert_eq!(conns.typed_rows[0][10], SqlValue::I32(4096));

        // Exact SSMS session probe on sys.dm_exec_sessions
        let sess = eng
            .execute(
                "SELECT session_id, endpoint_id, is_user_process, login_name, \
                 database_id, quoted_identifier, ansi_nulls, transaction_isolation_level, \
                 lock_timeout, open_transaction_count \
                 FROM sys.dm_exec_sessions WHERE session_id = @@SPID",
            )
            .unwrap();
        assert_eq!(sess.rows.len(), 1);
        assert_eq!(sess.typed_columns[0].sql_type, SqlType::SmallInt);
        assert_eq!(sess.typed_columns[1].sql_type, SqlType::Int);
        assert_eq!(sess.typed_columns[2].sql_type, SqlType::Bit);
        assert_eq!(sess.typed_rows[0][0], SqlValue::I16(51));
        assert_eq!(sess.typed_rows[0][1], SqlValue::I32(4));
        assert_eq!(sess.typed_rows[0][2], SqlValue::Bool(true));
        assert_eq!(sess.typed_rows[0][3], SqlValue::String("sa".into()));
        assert_eq!(sess.typed_rows[0][4], SqlValue::I16(1));
        assert_eq!(sess.typed_rows[0][7], SqlValue::I16(2));
        assert_eq!(sess.typed_rows[0][8], SqlValue::I32(-1));

        // Typed sys.dm_exec_requests probe
        let reqs = eng
            .execute(
                "SELECT session_id, request_id, start_time, status, command, sql_handle, \
                 database_id, connection_id, transaction_isolation_level, open_transaction_count \
                 FROM sys.dm_exec_requests WHERE session_id = @@SPID",
            )
            .unwrap();
        assert_eq!(reqs.rows.len(), 1);
        assert_eq!(reqs.typed_columns[0].sql_type, SqlType::SmallInt);
        assert_eq!(reqs.typed_columns[1].sql_type, SqlType::Int);
        assert_eq!(reqs.typed_columns[2].sql_type, SqlType::DateTime);
        assert_eq!(reqs.typed_columns[5].sql_type, SqlType::VarBinary { max: Some(64) });
        assert_eq!(reqs.typed_columns[7].sql_type, SqlType::UniqueIdentifier);
        assert_eq!(reqs.typed_rows[0][0], SqlValue::I16(51));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_jdbc_metadata_procs_widened_types_host_info_and_implicit_transactions() {
        let dir = temp_engine_dir("jdbc_dbeaver_fixes");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // 1. Widened inferred NVarChar max_len on system views (row 0 = "dbo" 3 chars, row 1 = "guest" 5 chars)
        let schemas = eng.execute("SELECT name FROM sys.schemas ORDER BY schema_id ASC").unwrap();
        assert!(schemas.rows.len() >= 4);
        assert_eq!(schemas.typed_columns[0].sql_type, SqlType::NVarChar { max: Some(4000) });

        let types_rs = eng.execute("SELECT * FROM sys.types WHERE is_user_defined = 0 ORDER BY name").unwrap();
        assert!(!types_rs.rows.is_empty());
        assert_eq!(types_rs.typed_columns[0].sql_type, SqlType::NVarChar { max: Some(4000) });

        // 2. sys.dm_os_host_info with host_service_pack_level, host_sku, os_language_version
        let host = eng
            .execute(
                "SELECT host_platform, host_distribution, host_release, \
                 host_service_pack_level, host_sku, os_language_version, host_architecture \
                 FROM sys.dm_os_host_info",
            )
            .unwrap();
        assert_eq!(host.rows.len(), 1);
        assert_eq!(host.typed_rows[0][3], SqlValue::String(String::new()));
        assert_eq!(host.typed_rows[0][4], SqlValue::I32(0));
        assert_eq!(host.typed_rows[0][5], SqlValue::I32(1033));

        // 3. SET IMPLICIT_TRANSACTIONS ON/OFF (JDBC setAutoCommit(false) + rollback/commit)
        eng.execute("CREATE TABLE tx_test (id INT PRIMARY KEY, v VARCHAR(20))").unwrap();
        eng.execute("SET IMPLICIT_TRANSACTIONS ON").unwrap();
        eng.execute("INSERT INTO tx_test VALUES (1, 'uncommitted')").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "1");
        eng.execute("ROLLBACK").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "0");
        assert_eq!(eng.execute("SELECT COUNT(*) FROM tx_test").unwrap().rows[0][0], "0");

        eng.execute("INSERT INTO tx_test VALUES (2, 'committed')").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "1");
        eng.execute("COMMIT").unwrap();
        assert_eq!(eng.execute("SELECT @@TRANCOUNT").unwrap().rows[0][0], "0");
        assert_eq!(eng.execute("SELECT COUNT(*) FROM tx_test").unwrap().rows[0][0], "1");
        eng.execute("SET IMPLICIT_TRANSACTIONS OFF").unwrap();

        // 4. JDBC metadata system stored procedures
        eng.execute("CREATE DATABASE JdbcDB").unwrap();
        eng.execute("USE JdbcDB").unwrap();
        eng.execute(
            "CREATE TABLE depts (dept_id INT IDENTITY(1,1) PRIMARY KEY, dept_name NVARCHAR(50) NOT NULL)",
        )
        .unwrap();
        eng.execute(
            "CREATE TABLE emps (emp_id INT PRIMARY KEY, dept_id INT FOREIGN KEY REFERENCES depts(dept_id), email VARCHAR(100))",
        )
        .unwrap();
        eng.execute("CREATE INDEX IX_emps_email ON emps (email)").unwrap();
        eng.execute("CREATE PROCEDURE dbo.usp_Ping @x INT AS BEGIN SELECT @x; END")
            .unwrap();

        let cols = eng
            .execute("EXEC sp_columns_100 @table_name = 'depts', @table_owner = 'dbo'")
            .unwrap();
        assert_eq!(cols.typed_columns.len(), 29);
        assert_eq!(cols.rows.len(), 2);
        assert_eq!(cols.rows[0][3], "dept_id");
        assert_eq!(cols.rows[0][21], "1"); // SS_IS_IDENTITY

        let pkeys = eng
            .execute("EXEC sp_pkeys @table_name = 'emps', @table_owner = 'dbo'")
            .unwrap();
        assert_eq!(pkeys.typed_columns.len(), 6);
        assert_eq!(pkeys.rows.len(), 1);
        assert_eq!(pkeys.rows[0][3], "emp_id");

        let fkeys = eng
            .execute("EXEC sp_fkeys @fktable_name = 'emps'")
            .unwrap();
        assert_eq!(fkeys.typed_columns.len(), 14);
        assert_eq!(fkeys.rows.len(), 1);
        assert_eq!(fkeys.rows[0][2], "depts");
        assert_eq!(fkeys.rows[0][3], "dept_id");
        assert_eq!(fkeys.rows[0][6], "emps");
        assert_eq!(fkeys.rows[0][7], "dept_id");

        let stats = eng
            .execute("EXEC sp_statistics_100 @table_name = 'emps', @table_owner = 'dbo'")
            .unwrap();
        assert_eq!(stats.typed_columns.len(), 13);
        assert!(stats.rows.len() >= 2); // PK + IX_emps_email

        let procs = eng
            .execute("EXEC sp_stored_procedures @sp_name = 'usp_%'")
            .unwrap();
        assert_eq!(procs.typed_columns.len(), 8);
        assert_eq!(procs.rows.len(), 1);
        assert_eq!(procs.rows[0][2], "usp_Ping;1");

        let dt_info = eng
            .execute("EXEC sp_datatype_info_100 @ODBCVer = 3")
            .unwrap();
        assert_eq!(dt_info.typed_columns.len(), 20);
        assert!(dt_info.rows.len() >= 20);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rt_errors(r: &ExecResult) -> Vec<i32> {
        r.events
            .iter()
            .filter_map(|e| match e {
                ExecEvent::Error(x) if x.number != 3621 => Some(x.number),
                _ => None,
            })
            .collect()
    }

    /// RT: erro de statement nao aborta o lote; erros mapeados por numero; truncamento; IDENTITY_INSERT;
    /// TRUNCATE em transacao; DONE_COUNT com 0; UPDATE @v; 134/137.
    #[test]
    fn test_rt_statement_errors_continue_batch_and_error_numbers() {
        let dir = temp_engine_dir("rt1");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute(
            "CREATE TABLE a1(id INT PRIMARY KEY, v VARCHAR(5) NOT NULL); \
             CREATE TABLE ttr(a INT); INSERT ttr VALUES (1),(2); \
             CREATE TABLE tid(id INT IDENTITY(1,1) PRIMARY KEY, x INT)",
        )
        .unwrap();

        // erro no meio: o resto roda e o result set final chega
        let r = eng
            .execute(
                "INSERT a1 VALUES (1,'a'); INSERT a1 VALUES (1,'dup'); INSERT a1 VALUES (2,'b'); SELECT COUNT(*) FROM a1",
            )
            .unwrap();
        assert_eq!(rt_errors(&r), vec![2627]);
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_i64().unwrap(), 2);
        // erro na unica/ultima instrucao => Err (contrato antigo)
        assert!(matches!(
            eng.execute("INSERT a1 VALUES (1,'dup')"),
            Err(CasError::Sql { number: 2627, .. })
        ));
        // 2628 truncamento
        assert!(matches!(
            eng.execute("INSERT a1 VALUES (3,'abcdefghij')"),
            Err(CasError::Sql { number: 2628, .. })
        ));
        // 2714 objeto existente
        assert!(matches!(
            eng.execute("CREATE TABLE a1(x INT)"),
            Err(CasError::Sql { number: 2714, .. })
        ));
        // 8101
        assert!(matches!(
            eng.execute("SET IDENTITY_INSERT tid ON; INSERT tid VALUES (600,4)"),
            Err(CasError::Sql { number: 8101, .. })
        ));
        // IDENTITY_INSERT avanca o seed
        eng.execute("SET IDENTITY_INSERT tid ON; INSERT tid(id,x) VALUES (1000,1); SET IDENTITY_INSERT tid OFF; INSERT tid(x) VALUES (2)")
            .unwrap();
        let r = eng.execute("SELECT MAX(id) FROM tid").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 1001);
        // TRUNCATE desfeito por ROLLBACK
        let r = eng
            .execute("BEGIN TRAN; TRUNCATE TABLE ttr; ROLLBACK; SELECT COUNT(*) FROM ttr")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 2);
        // UPDATE com 0 linhas emite contagem 0
        let r = eng.execute("UPDATE a1 SET v='q' WHERE id=-5").unwrap();
        assert!(r.events.contains(&ExecEvent::Count(0)));
        // SET sem DONE_COUNT
        let r = eng.execute("SET NOCOUNT OFF").unwrap();
        assert!(r.events.is_empty());
        // UPDATE SET @v
        let r = eng
            .execute("DECLARE @x INT; UPDATE a1 SET @x=id WHERE id=2; SELECT @x")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 2);
        // 134 / 137
        assert!(matches!(
            eng.execute("DECLARE @a INT; DECLARE @a INT"),
            Err(CasError::Sql { number: 134, .. })
        ));
        assert!(matches!(
            eng.execute("SELECT @naodecl"),
            Err(CasError::Sql { number: 137, .. })
        ));
        // ERROR_NUMBER() no CATCH
        let r = eng
            .execute("BEGIN TRY INSERT a1 VALUES (1,'d') END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 2627);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT rodada 2: estado do banco (927/942), SINGLE_USER (924), RESTRICTED_USER, ERROR_LINE real,
    /// DATEFORMAT dmy/LANGUAGE/DATEFIRST e ordem dos eventos do lote.
    #[test]
    fn test_rt2_db_state_error_line_dateformat_and_event_order() {
        let dir = temp_engine_dir("rt3");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE DATABASE rtdb; USE rtdb; CREATE TABLE tx(a INT)").unwrap();
        eng.execute("INSERT tx VALUES (1); USE master").unwrap();

        // SINGLE_USER: outra sessao dentro do banco => 924 no USE; sozinha entra
        let mut s1 = eng.new_session();
        let mut s2 = eng.new_session();
        eng.execute_in_session(&mut s1, "USE rtdb").unwrap();
        eng.execute_in_session(&mut s1, "ALTER DATABASE rtdb SET SINGLE_USER").unwrap();
        let e = eng.execute_in_session_strict(&mut s2, "USE rtdb").unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 924, .. }), "{:?}", e);
        eng.execute_in_session(&mut s1, "USE master").unwrap();
        eng.execute_in_session(&mut s2, "USE rtdb").unwrap();
        eng.execute_in_session(&mut s2, "USE master; ALTER DATABASE rtdb SET MULTI_USER").unwrap();

        // OFFLINE => 942
        eng.execute_in_session(&mut s2, "ALTER DATABASE rtdb SET OFFLINE").unwrap();
        let e = eng.execute_in_session_strict(&mut s1, "USE rtdb").unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 942, .. }), "{:?}", e);
        eng.execute_in_session(&mut s2, "ALTER DATABASE rtdb SET ONLINE").unwrap();

        // RESTORING (estado do catalogo) => 927 no USE, no SELECT por 3 partes e no BACKUP (3142)
        eng.catalog
            .lock()
            .unwrap()
            .alter_database_state("rtdb", DatabaseState::Restoring)
            .unwrap();
        for sql in ["USE rtdb", "SELECT * FROM rtdb.dbo.tx"] {
            let e = eng.execute_in_session_strict(&mut s1, sql).unwrap_err();
            assert!(matches!(e, CasError::Sql { number: 927, .. }), "{} {:?}", sql, e);
        }
        let e = eng
            .execute_in_session_strict(&mut s1, "BACKUP DATABASE rtdb TO DISK='x.bak'")
            .unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 3142, .. }), "{:?}", e);
        eng.catalog
            .lock()
            .unwrap()
            .alter_database_state("rtdb", DatabaseState::Online)
            .unwrap();

        // ERROR_LINE real: relativo ao lote e ao CREATE PROC
        eng.execute_in_session(&mut s1, "USE master").unwrap();
        eng.execute_in_session(&mut s2, "USE master").unwrap();
        let r = eng
            .execute("USE rtdb;\nSELECT 1 AS a;\n\nSELECT 1/0 AS x;\nSELECT 'fim' AS f")
            .unwrap();
        let line = r
            .events
            .iter()
            .find_map(|e| match e {
                ExecEvent::Error(x) if x.number == 8134 => Some(x.line),
                _ => None,
            })
            .unwrap();
        assert_eq!(line, 4);
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "fim");
        eng.execute("CREATE PROCEDURE rtp AS\nBEGIN\n  SELECT 1 AS a;\n  SELECT 1/0 AS b;\nEND").unwrap();
        let r = eng
            .execute("SELECT 'antes' AS r0;\nEXEC rtp;\nSELECT 'depois' AS r9")
            .unwrap();
        let e = r
            .events
            .iter()
            .find_map(|e| match e {
                ExecEvent::Error(x) if x.number == 8134 => Some(x.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!((e.line, e.procedure.as_str()), (4, "rtp"));
        // ordem dos eventos: RS(antes), RS(a), Error, 3621 nao (SELECT), RS(depois)
        let kinds: Vec<&str> = r
            .events
            .iter()
            .map(|e| match e {
                ExecEvent::ResultSet(_) => "rs",
                ExecEvent::Error(_) => "err",
                ExecEvent::Count(_) => "cnt",
                ExecEvent::Info(_) => "info",
            })
            .collect();
        assert_eq!(kinds, vec!["rs", "rs", "err", "rs"]);
        let r = eng
            .execute("BEGIN TRY\n SELECT 1;\n SELECT 1/0;\nEND TRY\nBEGIN CATCH\n SELECT ERROR_LINE() AS el;\nEND CATCH")
            .unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_i64().unwrap(), 3);

        // DATEFORMAT dmy / LANGUAGE / DATEFIRST
        let r = eng
            .execute("SET DATEFORMAT dmy; SELECT CAST('25/12/2026' AS date), CAST('01/02/2026' AS date)")
            .unwrap();
        let rs = r.result_sets.last().unwrap();
        assert_eq!(rs.rows[0][0].to_string_repr(), "2026-12-25");
        assert_eq!(rs.rows[0][1].to_string_repr(), "2026-02-01");
        let r = eng.execute("SET DATEFORMAT mdy; SELECT CAST('12/25/2026' AS date)").unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "2026-12-25");
        let r = eng
            .execute("SET LANGUAGE British; SELECT CAST('25/12/2026' AS date), @@DATEFIRST")
            .unwrap();
        let rs = r.result_sets.last().unwrap();
        assert_eq!(rs.rows[0][0].to_string_repr(), "2026-12-25");
        assert_eq!(rs.rows[0][1].to_i64().unwrap(), 1);
        let r = eng
            .execute("SET DATEFIRST 1; SELECT DATEPART(weekday,'2026-11-23')")
            .unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_i64().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT: triggers (ROLLBACK, INSTEAD OF, IF UPDATE), view simples, OUTPUT posicional com DEFAULT,
    /// MERGE $action, ENABLE/DISABLE TRIGGER, NOCHECK CONSTRAINT, SET ROWCOUNT, leitura nao confirmada.
    #[test]
    fn test_rt_triggers_views_proc_output_merge_and_isolation() {
        let dir = temp_engine_dir("rt2");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute(
            "CREATE TABLE tt(id INT PRIMARY KEY, a INT); CREATE TABLE audit(msg VARCHAR(50)); \
             CREATE TABLE tv(id INT PRIMARY KEY, x INT)",
        )
        .unwrap();
        eng.execute("CREATE TRIGGER trg_rb ON tt AFTER INSERT AS BEGIN IF EXISTS (SELECT 1 FROM inserted WHERE a<0) ROLLBACK TRANSACTION END")
            .unwrap();
        let _ = eng.execute("INSERT tt VALUES (1,5); INSERT tt VALUES (2,-1)");
        let r = eng.execute("SELECT COUNT(*) FROM tt").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 1);

        eng.execute("CREATE TRIGGER trg_io ON tv INSTEAD OF DELETE AS BEGIN INSERT audit VALUES ('io') END")
            .unwrap();
        eng.execute("INSERT tv VALUES (1,1),(2,2); DELETE tv WHERE id=1").unwrap();
        let r = eng
            .execute("SELECT COUNT(*) FROM tv; SELECT COUNT(*) FROM audit")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 2);
        assert_eq!(r.result_sets[1].rows[0][0].to_i64().unwrap(), 1);

        eng.execute("CREATE TRIGGER trg_u ON tv AFTER UPDATE AS BEGIN IF UPDATE(x) INSERT audit VALUES ('x'); IF UPDATE(id) INSERT audit VALUES ('id') END")
            .unwrap();
        eng.execute("DELETE audit; UPDATE tv SET x=9 WHERE id=2").unwrap();
        let r = eng.execute("SELECT msg FROM audit").unwrap();
        assert_eq!(r.result_sets[0].rows.len(), 1);
        eng.execute("DISABLE TRIGGER trg_u ON tv; DELETE audit; UPDATE tv SET x=10").unwrap();
        let r = eng.execute("SELECT COUNT(*) FROM audit").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 0);

        // proc com DEFAULT no meio + OUTPUT posicional
        eng.execute("CREATE PROCEDURE p2 @a INT, @b INT = 10, @out INT OUTPUT AS BEGIN SET @out=@a+@b; RETURN 42; END")
            .unwrap();
        let r = eng
            .execute("DECLARE @o INT; EXEC p2 5, 6, @o OUTPUT; SELECT @o")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 11);

        // MERGE ... OUTPUT $action
        let r = eng
            .execute("MERGE tv AS t USING (SELECT 2 AS id, 7 AS x UNION ALL SELECT 5, 5) AS s ON t.id=s.id WHEN MATCHED THEN UPDATE SET x=s.x WHEN NOT MATCHED THEN INSERT (id,x) VALUES (s.id,s.x) OUTPUT $action, inserted.id;")
            .unwrap();
        let acts: Vec<String> = r.result_sets[0].rows.iter().map(|x| x[0].to_string_repr()).collect();
        assert_eq!(acts, vec!["UPDATE".to_string(), "INSERT".to_string()]);

        // view simples
        eng.execute("CREATE VIEW vs AS SELECT id, x FROM tv").unwrap();
        eng.execute("INSERT vs(id,x) VALUES (60,6); UPDATE vs SET x=66 WHERE id=60").unwrap();
        let r = eng.execute("SELECT x FROM tv WHERE id=60").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 66);
        eng.execute("DELETE FROM vs WHERE id=60").unwrap();

        // NOCHECK CONSTRAINT
        eng.execute("CREATE TABLE tck(a INT, CONSTRAINT ck1 CHECK (a>0))").unwrap();
        assert!(eng.execute("INSERT tck VALUES (-1)").is_err());
        eng.execute("ALTER TABLE tck NOCHECK CONSTRAINT ck1; INSERT tck VALUES (-1)").unwrap();
        assert!(eng.execute("ALTER TABLE tck CHECK CONSTRAINT ck1; INSERT tck VALUES (-2)").is_err());

        // SET ROWCOUNT
        let r = eng
            .execute("SET ROWCOUNT 1; SELECT id FROM tv; SET ROWCOUNT 0")
            .unwrap();
        assert_eq!(r.result_sets[0].rows.len(), 1);

        // READ COMMITTED nao enxerga insert nao confirmado de outra sessao
        let mut s1 = eng.new_session();
        let mut s2 = eng.new_session();
        eng.execute_in_session(&mut s1, "BEGIN TRAN; INSERT tv VALUES (900,1)").unwrap();
        let r = eng
            .execute_in_session(&mut s2, "SELECT COUNT(*) FROM tv WHERE id=900")
            .unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), 0);
        eng.execute_in_session(&mut s1, "ROLLBACK").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rt2_i(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
        let r = eng.execute(sql).unwrap();
        r.result_sets
            .last()
            .map(|rs| rs.rows.iter().map(|x| x.iter().map(|v| v.to_string_repr()).collect()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn test_merge_wal_by_source_and_committed_scan() {
        let dir = temp_engine_dir("merge_wal");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE g1(id INT PRIMARY KEY, v INT); INSERT g1 VALUES (1,10),(2,20)").unwrap();
        let mut s = eng.new_session();
        eng.execute_in_session_strict(
            &mut s,
            "BEGIN TRAN; MERGE g1 AS t USING (SELECT 2 AS id) AS s ON t.id=s.id \
             WHEN NOT MATCHED BY SOURCE THEN UPDATE SET v=99; \
             INSERT g1 VALUES (3,30); \
             MERGE g1 AS t USING (SELECT 2 AS id) AS s ON t.id=s.id \
             WHEN NOT MATCHED BY SOURCE THEN DELETE;",
        )
        .unwrap();
        let tid = s.current_txn.unwrap();
        let records = {
            let mut wal = eng.wal.lock().unwrap();
            wal.flush_buffer().unwrap();
            wal.read_all().unwrap()
        };
        let changes: Vec<_> = records.iter().filter(|r| r.txn_id == tid.0).map(|r| &r.rtype).collect();
        assert!(matches!(
            changes.as_slice(),
            [WalRecordType::Begin, WalRecordType::Update { before, after, .. }, WalRecordType::Insert { .. },
             WalRecordType::Delete { before: deleted, .. }, WalRecordType::Delete { .. }]
                if before != after && after == deleted
        ));
        let sql = "SELECT id,v FROM g1 ORDER BY id";
        assert_eq!(eng.execute_in_session(&mut s, sql).unwrap().rows, vec![vec!["2", "20"]]);
        assert_eq!(eng.execute(sql).unwrap().rows, vec![vec!["1", "10"], vec!["2", "20"]]);
        eng.execute_in_session(&mut s, "ROLLBACK").unwrap();
        assert_eq!(eng.execute(sql).unwrap().rows, vec![vec!["1", "10"], vec!["2", "20"]]);
        eng.close_session(&mut s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_matched_update_fk() {
        let dir = temp_engine_dir("merge_fk");
        let mut eng = Engine::open(dir.clone()).unwrap();
        let mut s = eng.new_session();
        for (parent, child, action, expected) in [
            ("p_cas", "c_cas", "CASCADE", "2"),
            ("p_null", "c_null", "SET NULL", "NULL"),
            ("p_def", "c_def", "SET DEFAULT", "0"),
            ("p_noact", "c_noact", "NO ACTION", "1"),
        ] {
            eng.execute(&format!(
                "CREATE TABLE {parent}(id INT PRIMARY KEY); \
                 CREATE TABLE {child}(id INT PRIMARY KEY, pid INT NULL DEFAULT 0 REFERENCES {parent}(id) ON UPDATE {action}); \
                 INSERT {parent} VALUES (0),(1); INSERT {child} VALUES (10,1)"
            ))
            .unwrap();
            let result = eng.execute_in_session_strict(&mut s, &format!(
                "MERGE {parent} AS t USING (SELECT 1 AS id) AS s ON t.id=s.id WHEN MATCHED THEN UPDATE SET id=2;"
            ));
            if action == "NO ACTION" {
                assert!(matches!(result, Err(CasError::Sql { number: 547, .. })));
                assert_eq!(eng.execute("SELECT id FROM p_noact WHERE id=1").unwrap().rows, vec![vec!["1"]]);
            } else {
                result.unwrap();
            }
            assert_eq!(eng.execute(&format!("SELECT pid FROM {child}")).unwrap().rows, vec![vec![expected]]);
        }
        eng.close_session(&mut s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_unique_index_rollback() {
        let dir = temp_engine_dir("merge_unique");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute(
            "CREATE TABLE g1(id INT PRIMARY KEY, v INT); CREATE UNIQUE INDEX ux_v ON g1(v); \
             INSERT g1 VALUES (1,10),(2,20)",
        )
        .unwrap();
        let mut s = eng.new_session();
        for sql in [
            "MERGE g1 AS t USING (SELECT 3 AS id) AS s ON t.id=s.id \
             WHEN NOT MATCHED THEN INSERT (id,v) VALUES (s.id,10);",
            "MERGE g1 AS t USING (SELECT 1 AS id) AS s ON t.id=s.id WHEN MATCHED THEN UPDATE SET v=20;",
            "MERGE g1 AS t USING (SELECT 2 AS id) AS s ON t.id=s.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET v=20;",
        ] {
            let err = eng.execute_in_session_strict(&mut s, sql).unwrap_err();
            assert!(matches!(err, CasError::Sql { number: 2601, .. }), "{err:?}");
            assert_eq!(eng.execute("SELECT id,v FROM g1 ORDER BY id").unwrap().rows, vec![vec!["1", "10"], vec!["2", "20"]]);
            assert_eq!(eng.execute("SELECT id FROM g1 WHERE v=10").unwrap().rows, vec![vec!["1"]]);
            assert_eq!(eng.execute("SELECT id FROM g1 WHERE v=20").unwrap().rows, vec![vec!["2"]]);
        }
        eng.close_session(&mut s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT2 item 1a: UPDATE+DELETE / INSERT+DELETE da mesma linha, SAVE TRAN, tabela sem PK.
    #[test]
    fn test_rt2_rollback_same_row_multiple_times() {
        let dir = temp_engine_dir("rt2a");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE g1(id INT PRIMARY KEY, v INT); INSERT g1 VALUES (1,10),(2,20); CREATE TABLE h1(id INT, v INT); INSERT h1 VALUES (1,10),(2,20)").unwrap();
        eng.execute("BEGIN TRAN; UPDATE g1 SET v=99 WHERE id=1; DELETE FROM g1 WHERE id=1; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT id,v FROM g1 ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]]);
        eng.execute("BEGIN TRAN; INSERT g1 VALUES (3,30); DELETE FROM g1 WHERE id=3; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM g1"), vec![vec!["2"]]);
        eng.execute("INSERT g1 VALUES (3,33)").unwrap();
        eng.execute("DELETE FROM g1 WHERE id=3").unwrap();
        eng.execute("BEGIN TRAN; INSERT g1 VALUES (9,90); UPDATE g1 SET v=91 WHERE id=9; DELETE FROM g1 WHERE id=9; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM g1"), vec![vec!["2"]]);
        eng.execute("BEGIN TRAN; UPDATE g1 SET v=v+1000; DELETE FROM g1; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT id,v FROM g1 ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]]);
        eng.execute("BEGIN TRAN; UPDATE g1 SET id=40 WHERE id=1; DELETE FROM g1 WHERE id=40; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT id,v FROM g1 ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]]);
        // SAVE TRAN + DELETE + ROLLBACK TRAN sp + ROLLBACK
        eng.execute("BEGIN TRAN; UPDATE g1 SET v=5 WHERE id=1; SAVE TRAN s; DELETE FROM g1 WHERE id=1; ROLLBACK TRAN s; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT v FROM g1 WHERE id=1"), vec![vec!["10"]]);
        // heap sem PK
        eng.execute("BEGIN TRAN; UPDATE h1 SET v=99 WHERE id=1; DELETE FROM h1 WHERE id=1; ROLLBACK").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT id,v FROM h1 ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]]);
        // XACT_ABORT + conexao fechada no meio
        let mut s = eng.new_session();
        eng.execute_in_session(&mut s, "BEGIN TRAN; UPDATE g1 SET v=77 WHERE id=2; DELETE FROM g1 WHERE id=2").unwrap();
        eng.close_session(&mut s);
        assert_eq!(rt2_i(&mut eng, "SELECT id,v FROM g1 ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT2 item 1b: DDL transacional.
    #[test]
    fn test_rt2_ddl_rollback() {
        let dir = temp_engine_dir("rt2b");
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            eng.execute("CREATE TABLE r1(id INT PRIMARY KEY, v INT); INSERT r1 VALUES (1,10),(2,20),(3,30); CREATE TABLE r2(id INT, v INT, w INT); INSERT r2 VALUES (1,1,1)").unwrap();
            eng.execute("CREATE PROCEDURE p5 AS SELECT 5; CREATE VIEW vv AS SELECT id FROM r1").unwrap();
            eng.execute("BEGIN TRAN; DROP TABLE r1; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM r1"), vec![vec!["3"]]);
            assert!(eng.execute("INSERT r1 VALUES (1,99)").is_err()); // PK segue imposta
            eng.execute("BEGIN TRAN; ALTER TABLE r2 DROP COLUMN w; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM sys.columns c JOIN sys.tables t ON t.object_id=c.object_id WHERE t.name='r2'"), vec![vec!["3"]]);
            eng.execute("BEGIN TRAN; ALTER TABLE r2 ADD novo INT; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM sys.columns c JOIN sys.tables t ON t.object_id=c.object_id WHERE t.name='r2'"), vec![vec!["3"]]);
            eng.execute("BEGIN TRAN; DROP PROCEDURE p5; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "EXEC p5"), vec![vec!["5"]]);
            eng.execute("BEGIN TRAN; CREATE INDEX ixz ON r2(v); ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM sys.indexes WHERE name='ixz'"), vec![vec!["0"]]);
            eng.execute("BEGIN TRAN; EXEC sp_rename 'r2', 'r2n'; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM r2"), vec![vec!["1"]]);
            eng.execute("BEGIN TRAN; TRUNCATE TABLE r1; DROP VIEW vv; CREATE SCHEMA sx; ROLLBACK").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM r1"), vec![vec!["3"]]);
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM vv"), vec![vec!["3"]]);
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM sys.schemas WHERE name='sx'"), vec![vec!["0"]]);
            // COMMIT mantem o DDL
            eng.execute("BEGIN TRAN; ALTER TABLE r2 ADD novo INT; COMMIT").unwrap();
            assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM sys.columns c JOIN sys.tables t ON t.object_id=c.object_id WHERE t.name='r2'"), vec![vec!["4"]]);
        }
        // persistencia apos reinicio
        let mut eng = Engine::open(dir.clone()).unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM r1"), vec![vec!["3"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT2 item 2: SET dentro de proc/trigger/sp_executesql/EXEC('..') nao vaza.
    #[test]
    fn test_rt2_set_scope_does_not_leak() {
        let dir = temp_engine_dir("rt2c");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE vk(id INT, v INT); INSERT vk VALUES (1,1),(2,2),(3,3)").unwrap();
        eng.execute("CREATE PROCEDURE vp_rc AS BEGIN SET ROWCOUNT 1; SET NOCOUNT ON; SET XACT_ABORT ON; SET DATEFIRST 1; SELECT 1 END").unwrap();
        eng.execute("EXEC vp_rc").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM vk").len(), 1);
        assert_eq!(rt2_i(&mut eng, "SELECT id FROM vk").len(), 3);
        assert_eq!(rt2_i(&mut eng, "SELECT @@DATEFIRST"), vec![vec!["7"]]);
        let r = eng.execute("EXEC vp_rc; SELECT 1/0; SELECT 'after'").unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "after");
        let r = eng.execute("INSERT vk VALUES (4,4)").unwrap();
        assert!(r.events.contains(&ExecEvent::Count(1)));
        eng.execute("EXEC sp_executesql N'SET ROWCOUNT 1'").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT id FROM vk").len(), 4);
        eng.execute("EXEC('SET NOCOUNT ON')").unwrap();
        let r = eng.execute("INSERT vk VALUES (5,5)").unwrap();
        assert!(r.events.contains(&ExecEvent::Count(1)));
        // NOCOUNT em trigger nao esconde a contagem do DML externo
        eng.execute("CREATE TRIGGER tr_nc ON vk AFTER INSERT AS BEGIN SET NOCOUNT ON; SELECT 1 AS x INTO #z END").unwrap();
        let r = eng.execute("INSERT vk VALUES (6,6)").unwrap();
        assert!(r.events.contains(&ExecEvent::Count(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT2 itens 3, 4 e 6.
    #[test]
    fn test_rt2_view_check_option_default_args_rowcount_var() {
        let dir = temp_engine_dir("rt2d");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE wbv(id INT, x INT); INSERT wbv VALUES (1,5),(2,6)").unwrap();
        eng.execute("CREATE VIEW dbo.wvc AS SELECT id,x FROM wbv WHERE x<1000 WITH CHECK OPTION").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM dbo.wvc"), vec![vec!["2"]]);
        eng.execute("INSERT INTO dbo.wvc VALUES (10,5)").unwrap();
        assert!(matches!(
            eng.execute("INSERT INTO dbo.wvc VALUES (11,5000)"),
            Err(CasError::Sql { number: 550, .. })
        ));
        assert!(matches!(
            eng.execute("UPDATE dbo.wvc SET x=9999 WHERE id=1"),
            Err(CasError::Sql { number: 550, .. })
        ));
        assert_eq!(rt2_i(&mut eng, "SELECT x FROM wbv WHERE id=1"), vec![vec!["5"]]);
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM wbv"), vec![vec!["3"]]);

        eng.execute("CREATE PROCEDURE dbo.pdo @a INT, @b INT = 10, @c INT = 0, @o INT OUTPUT AS SET @o = @a + @b + @c").unwrap();
        let r = eng.execute("DECLARE @o INT; EXEC dbo.pdo 1, DEFAULT, 3, @o OUTPUT; SELECT @o").unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "14");
        let r = eng.execute("DECLARE @o INT; EXEC dbo.pdo @a = 1, @b = DEFAULT, @c = 3, @o = @o OUTPUT; SELECT @o").unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "14");
        eng.execute("CREATE FUNCTION dbo.fwd(@x INT = 5) RETURNS INT AS BEGIN RETURN @x * 2 END").unwrap();
        assert_eq!(rt2_i(&mut eng, "SELECT dbo.fwd(DEFAULT)"), vec![vec!["10"]]);
        assert_eq!(rt2_i(&mut eng, "SELECT dbo.fwd(4)"), vec![vec!["8"]]);

        let r = eng.execute("DECLARE @n INT = 2; SET ROWCOUNT @n; SELECT id FROM wbv ORDER BY id; SET ROWCOUNT 0").unwrap();
        assert_eq!(r.result_sets[0].rows.len(), 2);

        // RAISERROR nao aborta com XACT_ABORT ON; THROW aborta
        let r = eng.execute("SET XACT_ABORT ON; RAISERROR('r16',16,1); SELECT 'after'").unwrap();
        assert_eq!(r.result_sets.last().unwrap().rows[0][0].to_string_repr(), "after");
        eng.execute("SET XACT_ABORT OFF").unwrap();
        // sp_addmessage + RAISERROR(numero)
        eng.execute("EXEC sp_addmessage 60001, 16, N'custom %s'").unwrap();
        match eng.execute("RAISERROR(60001,16,1,'x')") {
            Err(CasError::Sql { number: 60001, message }) => assert_eq!(message, "custom x"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        assert!(matches!(eng.execute("RAISERROR(50010,16,1)"), Err(CasError::Sql { number: 18054, .. })));
        // ROLLBACK em trigger => 3609 e lote abortado
        eng.execute("CREATE TABLE ttg(a INT); CREATE TRIGGER trg_rb2 ON ttg AFTER INSERT AS BEGIN ROLLBACK TRANSACTION; RAISERROR('neg',16,1) END").unwrap();
        let r = eng.execute("INSERT INTO ttg VALUES (-1); SELECT 'ALCANCOU'");
        assert!(r.is_err() || !r.unwrap().result_sets.iter().any(|rs| rs.rows.iter().any(|x| x[0].to_string_repr() == "ALCANCOU")));
        assert_eq!(rt2_i(&mut eng, "SELECT COUNT(*) FROM ttg"), vec![vec!["0"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RT2 item 5: constraints em tabela temporaria / variavel de tabela / tipo tabela; DROP TYPE e DROP SEQUENCE.
    #[test]
    fn test_rt2_table_variable_constraints_and_drop_dependencies() {
        let dir = temp_engine_dir("rt2e");
        let mut eng = Engine::open(dir.clone()).unwrap();
        assert!(matches!(
            eng.execute("DECLARE @t TABLE(id INT PRIMARY KEY, v INT); INSERT @t VALUES (1,1),(1,2)"),
            Err(CasError::Sql { number: 2627, .. })
        ));
        assert!(matches!(
            eng.execute("DECLARE @t TABLE(id INT NOT NULL, v INT CHECK (v>0)); INSERT @t VALUES (1,-1)"),
            Err(CasError::Sql { number: 547, .. })
        ));
        eng.execute("CREATE TYPE dbo.tt_item AS TABLE(id INT PRIMARY KEY, v NVARCHAR(10))").unwrap();
        assert!(matches!(
            eng.execute("DECLARE @t dbo.tt_item; INSERT @t VALUES (1,N'a'),(1,N'b')"),
            Err(CasError::Sql { number: 2627, .. })
        ));
        eng.execute("CREATE PROCEDURE dbo.ptv @t dbo.tt_item READONLY AS SELECT COUNT(*) FROM @t").unwrap();
        assert!(matches!(
            eng.execute("DROP TYPE dbo.tt_item"),
            Err(CasError::Sql { number: 3732, .. })
        ));
        eng.execute("CREATE SEQUENCE dbo.sq1 START WITH 1; CREATE TABLE dbo.ts(n INT DEFAULT (NEXT VALUE FOR dbo.sq1))").unwrap();
        assert!(matches!(
            eng.execute("DROP SEQUENCE dbo.sq1"),
            Err(CasError::Sql { number: 3729, .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regressao (prototipo REA-SQL): DEFAULT de tipo diferente da coluna e convertido ao tipo da coluna,
    // persiste apos reabrir; DEFAULT inconversivel falha no INSERT com 245.
    #[test]
    fn test_regress_default_converted_to_column_type() {
        let dir = temp_engine_dir("regress_default");
        let check = |eng: &mut Engine| {
            let r = eng.execute("SELECT a, f, s, d, b, dt FROM t").unwrap();
            assert_eq!(r.rows, vec![vec!["1", "7", "5", "1.00", "1", "2024-01-02 00:00:00"]], "{:?}", r.typed_rows);
            let row = &r.typed_rows[0];
            assert_eq!(row[1], SqlValue::F64(7.0));
            assert_eq!(row[2], SqlValue::String("5".into()));
            assert_eq!(row[3], SqlValue::Decimal { value: 100, scale: 2 });
            assert_eq!(row[4], SqlValue::Bool(true));
            assert!(matches!(row[5], SqlValue::DateTime(_)));
            let ty: Vec<SqlType> = r.typed_columns.iter().map(|c| c.sql_type.clone()).collect();
            assert!(matches!(ty[1], SqlType::Float { .. }), "{ty:?}");
            assert!(matches!(ty[2], SqlType::VarChar { .. }), "{ty:?}");
            assert!(matches!(ty[3], SqlType::Decimal { precision: 10, scale: 2 }), "{ty:?}");
            assert!(matches!(ty[4], SqlType::Bit), "{ty:?}");
            assert!(matches!(ty[5], SqlType::DateTime), "{ty:?}");
        };
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            eng.execute("CREATE TABLE t(a int, f float DEFAULT 7, s varchar(10) DEFAULT 5, d decimal(10,2) DEFAULT 1, b bit DEFAULT 'true', dt datetime DEFAULT '2024-01-02')").unwrap();
            eng.execute("INSERT t(a) VALUES(1)").unwrap();
            check(&mut eng);
            eng.execute("CREATE TABLE t2(a int, x int DEFAULT 'abc')").unwrap();
            assert!(matches!(eng.execute("INSERT t2(a) VALUES(1)"), Err(CasError::Sql { number: 245, .. })));
            assert_eq!(eng.execute("SELECT COUNT(*) FROM t2").unwrap().rows, vec![vec!["0"]]);
        }
        let mut eng = Engine::open(dir.clone()).unwrap();
        check(&mut eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regressao: RIGHT/FULL/CROSS JOIN e operadores de conjunto; RIGHT/FULL como alias sem JOIN e erro.
    #[test]
    fn test_regress_outer_joins_and_set_ops() {
        let dir = temp_engine_dir("regress_joins");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE TABLE a(id int, v varchar(5)); CREATE TABLE b(id int, w varchar(5))").unwrap();
        eng.execute("INSERT a VALUES (1,'a1'),(2,'a2'),(2,'a2'),(3,'a3'); INSERT b VALUES (2,'b2'),(4,'b4')").unwrap();
        let q = |eng: &mut Engine, sql: &str| eng.execute(sql).unwrap().rows;
        let right = vec![vec!["2", "a2", "2", "b2"], vec!["2", "a2", "2", "b2"], vec!["NULL", "NULL", "4", "b4"]];
        for kw in ["RIGHT JOIN", "RIGHT OUTER JOIN"] {
            let sql = format!("SELECT a.id, a.v, b.id, b.w FROM a {kw} b ON a.id = b.id ORDER BY b.id, a.v");
            assert_eq!(q(&mut eng, &sql), right, "{kw}");
        }
        let full = vec![
            vec!["1", "a1", "NULL", "NULL"],
            vec!["2", "a2", "2", "b2"],
            vec!["2", "a2", "2", "b2"],
            vec!["3", "a3", "NULL", "NULL"],
            vec!["NULL", "NULL", "4", "b4"],
        ];
        for kw in ["FULL JOIN", "FULL OUTER JOIN"] {
            let sql = format!("SELECT a.id, a.v, b.id, b.w FROM a {kw} b ON a.id = b.id ORDER BY COALESCE(a.id, b.id), a.v");
            assert_eq!(q(&mut eng, &sql), full, "{kw}");
        }
        assert_eq!(q(&mut eng, "SELECT COUNT(*) FROM a CROSS JOIN b"), vec![vec!["8"]]);
        assert_eq!(
            q(&mut eng, "SELECT a.id, b.id FROM a CROSS JOIN b WHERE a.id = 1 ORDER BY b.id"),
            vec![vec!["1", "2"], vec!["1", "4"]]
        );
        assert_eq!(q(&mut eng, "SELECT id FROM a UNION SELECT id FROM b ORDER BY id"), vec![vec!["1"], vec!["2"], vec!["3"], vec!["4"]]);
        assert_eq!(
            q(&mut eng, "SELECT id FROM a UNION ALL SELECT id FROM b ORDER BY id"),
            vec![vec!["1"], vec!["2"], vec!["2"], vec!["2"], vec!["3"], vec!["4"]]
        );
        assert_eq!(q(&mut eng, "SELECT id FROM a EXCEPT SELECT id FROM b ORDER BY id"), vec![vec!["1"], vec!["3"]]);
        assert_eq!(q(&mut eng, "SELECT id FROM a INTERSECT SELECT id FROM b"), vec![vec!["2"]]);
        for sql in ["SELECT * FROM a RIGHT", "SELECT * FROM a FULL", "SELECT * FROM a RIGHT b ON a.id = b.id"] {
            assert!(matches!(eng.execute(sql), Err(CasError::Sql { number: 102 | 156, .. })), "{sql}: {:?}", eng.execute(sql).map(|r| r.rows));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regressao: BETWEEN com NULL segue logica de 3 valores; GROUP BY e DISTINCT concordam na collation CI.
    #[test]
    fn test_regress_between_3vl_and_ci_grouping() {
        let dir = temp_engine_dir("regress_3vl_ci");
        let mut eng = Engine::open(dir.clone()).unwrap();
        let r = eng.execute("SELECT CASE WHEN 5 BETWEEN NULL AND 3 THEN 1 WHEN NOT (5 BETWEEN NULL AND 3) THEN 0 ELSE -1 END").unwrap();
        assert_eq!(r.rows, vec![vec!["0"]]);
        let r = eng.execute("SELECT CASE WHEN 1 BETWEEN NULL AND 3 THEN 1 WHEN NOT (1 BETWEEN NULL AND 3) THEN 0 ELSE -1 END").unwrap();
        assert_eq!(r.rows, vec![vec!["-1"]]);
        eng.execute("CREATE TABLE p(n varchar(10)); INSERT p VALUES ('Ana'),('ana'),('ANA'),('Bia')").unwrap();
        let g = eng.execute("SELECT COUNT(*) FROM p GROUP BY n ORDER BY COUNT(*)").unwrap();
        assert_eq!(g.rows, vec![vec!["1"], vec!["3"]]);
        let d = eng.execute("SELECT COUNT(*) FROM (SELECT DISTINCT n FROM p) x").unwrap();
        assert_eq!(d.rows, vec![vec!["2"]]);
        let c = eng.execute("SELECT COUNT(DISTINCT n) FROM p").unwrap();
        assert_eq!(c.rows, vec![vec!["2"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R15-J P0: o spid de 16 bits dava a volta e a conexão nova recebia o spid de uma sessão viva (herdava EXECUTE AS,
    /// cursores e cancelamento; ao sair, derrubava a outra com 596). Agora o spid nunca repete o de uma sessão viva, fica em
    /// 52..=32767 (`@@SPID` smallint) e o fim da sessão apaga os cursores e o cancelamento dela.
    #[test]
    fn spid_nunca_repete_sessao_viva_e_fim_da_sessao_limpa_o_estado() {
        let dir = temp_engine_dir("spid_wrap");
        let eng = Engine::open_with_buffer_pool(dir.clone(), 64).unwrap();
        let mut a = eng.new_session();
        eng.execute_in_session(&mut a, "DECLARE segredo CURSOR FOR SELECT 1 AS x; OPEN segredo").unwrap();
        assert_eq!(procedural::cursor_status(a.session_id, "segredo"), 1);
        for _ in 0..66_000 {
            let mut b = eng.new_session();
            assert_ne!(b.session_id, a.session_id);
            assert!((52..=32767).contains(&b.session_id), "{}", b.session_id);
            eng.close_session(&mut b);
        }
        let sa = a.session_id;
        cassql_types::cancel::request(sa);
        eng.close_session(&mut a);
        assert_eq!(procedural::cursor_status(sa, "segredo"), -3);
        assert!(!cassql_types::cancel::requested(sa));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_eval_expr_recursion_guard_returns_8631() {
        let dir = temp_engine_dir("eval_depth_8631");
        let eng = Engine::open_with_buffer_pool(dir.clone(), 64).unwrap();
        let mut sess = eng.new_session();
        let row = RowContext::empty();
        let ctes = CteMap::new();

        // Build a 300-deep nested binary expression directly (exceeds MAX_EVAL_EXPR_DEPTH = 256)
        let mut expr = Expr::Literal(cassql_sql_parser::Literal::Int(1));
        for _ in 0..300 {
            expr = Expr::Binary {
                left: Box::new(Expr::Literal(cassql_sql_parser::Literal::Int(1))),
                op: cassql_sql_parser::BinOp::Add,
                right: Box::new(expr),
            };
        }
        let err = eval_expr(&eng, &mut sess, &expr, &row, &ctes, None).unwrap_err();
        assert!(
            matches!(err, CasError::Sql { number: 8631, .. }),
            "expected SQL error 8631, got {:?}",
            err
        );
        let (num, _, sev, _) = classify_error(&err);
        assert_eq!((num, sev), (8631, 17));

        // Ensure thread-local recursion counter was cleanly restored after error
        let ok_expr = Expr::Binary {
            left: Box::new(Expr::Literal(cassql_sql_parser::Literal::Int(2))),
            op: cassql_sql_parser::BinOp::Add,
            right: Box::new(Expr::Literal(cassql_sql_parser::Literal::Int(3))),
        };
        let val = eval_expr(&eng, &mut sess, &ok_expr, &row, &ctes, None).unwrap();
        assert_eq!(val.to_i64().unwrap(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_error_severidade_de_permissao_e_ddl_temporario() {
        // view e função temporárias (4103, 1074) e DISTINCT com OVER (10759) são severidade 15; DBCC sem permissão (2557, 2571) e
        // KILL (6102) são 14, como no SQL Server
        for (n, sev) in [(4103, 15), (1074, 15), (10759, 15), (2557, 14), (2571, 14), (6102, 14)] {
            let (num, _, got, _) = classify_error(&CasError::Sql { number: n, message: String::new() });
            assert_eq!((num, got), (n, sev), "erro {n}");
        }
    }

    #[test]
    fn test_restricted_user_returns_18456_state_38_and_allows_db_owner() {
        let dir = temp_engine_dir("restricted_user_18456");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE DATABASE rdb").unwrap();
        eng.execute("CREATE LOGIN u_normal WITH PASSWORD = 'StrongUser!2026'").unwrap();
        eng.execute("CREATE LOGIN u_owner WITH PASSWORD = 'StrongOwner!2026'").unwrap();
        eng.execute("USE rdb; CREATE USER u_normal FOR LOGIN u_normal; CREATE USER u_owner FOR LOGIN u_owner; ALTER ROLE db_owner ADD MEMBER u_owner; USE master").unwrap();
        eng.execute("ALTER DATABASE rdb SET RESTRICTED_USER").unwrap();

        // sysadmin (sa) is allowed
        let mut s_sa = eng.new_session();
        eng.execute_in_session_strict(&mut s_sa, "USE rdb").unwrap();
        eng.execute_in_session_strict(&mut s_sa, "USE master").unwrap();

        // db_owner is allowed
        let mut s_owner = eng.new_session();
        s_owner.login_name = "u_owner".to_string();
        eng.execute_in_session_strict(&mut s_owner, "USE rdb").unwrap();
        eng.execute_in_session_strict(&mut s_owner, "USE master").unwrap();

        // regular non-sysadmin / non-db_owner login gets authentic SQL Server error 18456 (state 38, sev 14)
        let mut s_norm = eng.new_session();
        s_norm.login_name = "u_normal".to_string();
        let err = eng.execute_in_session_strict(&mut s_norm, "USE rdb").unwrap_err();
        assert!(
            matches!(err, CasError::Sql { number: 18456, .. }),
            "expected SQL error 18456 for RESTRICTED_USER, got {:?}",
            err
        );
        let (num, state, sev, _) = classify_error(&err);
        assert_eq!((num, state, sev), (18456, 38, 14));

        eng.close_session(&mut s_sa);
        eng.close_session(&mut s_owner);
        eng.close_session(&mut s_norm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_loginproperty_is_locked_and_connections_counter() {
        let dir = temp_engine_dir("loginprop_conns");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE LOGIN lockme WITH PASSWORD = 'StrongLock!2026', CHECK_POLICY = ON")
            .unwrap();

        let r0 = eng.execute("SELECT LOGINPROPERTY('lockme', 'IsLocked')").unwrap();
        assert_eq!(r0.rows, vec![vec!["0"]]);

        // Trigger account lockout (default PasswordPolicy max_failed_attempts = 5)
        for _ in 0..5 {
            let _ = eng.auth.authenticate("lockme", "WrongPass!999");
        }
        let r1 = eng
            .execute("SELECT LOGINPROPERTY('lockme', 'IsLocked'), LOGINPROPERTY('lockme', 'BadPasswordCount'), LOGINPROPERTY('no_such_user', 'IsLocked')")
            .unwrap();
        assert_eq!(r1.rows, vec![vec!["1", "5", "NULL"]]);

        // Unlock and verify IsLocked returns 0 again
        eng.auth.unlock_login("lockme").unwrap();
        let r2 = eng.execute("SELECT LOGINPROPERTY('lockme', 'IsLocked')").unwrap();
        assert_eq!(r2.rows, vec![vec!["0"]]);

        // @@CONNECTIONS tracks cumulative sessions/connections monotonically
        let c0 = eng.execute("SELECT @@CONNECTIONS").unwrap().rows[0][0]
            .parse::<i32>()
            .unwrap();
        let mut s1 = eng.new_session();
        let mut s2 = eng.new_session();
        let c1 = eng.execute("SELECT @@CONNECTIONS").unwrap().rows[0][0]
            .parse::<i32>()
            .unwrap();
        assert!(c1 >= c0 + 2, "expected @@CONNECTIONS to increase by >= 2 ({} -> {})", c0, c1);
        eng.close_session(&mut s1);
        let c2 = eng.execute("SELECT @@CONNECTIONS").unwrap().rows[0][0]
            .parse::<i32>()
            .unwrap();
        assert!(c2 >= c1, "expected @@CONNECTIONS to stay monotonic after close ({} -> {})", c1, c2);
        eng.close_session(&mut s2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_user_rollback_immediate_libera_drop_database() {
        let dir = temp_engine_dir("kill_database");
        let eng = Engine::open(dir.clone()).unwrap();
        let mut admin = eng.new_session();
        let mut held = eng.new_session();
        eng.execute_in_session(&mut admin, "CREATE DATABASE alvo_kill").unwrap();
        eng.execute_in_session(&mut held, "USE alvo_kill").unwrap();
        let kills = eng.diag.subscribe_kills();
        let busy = eng.execute_in_session(&mut admin, "DROP DATABASE alvo_kill");
        assert!(matches!(busy, Err(CasError::Sql { number: 3702, .. })), "{busy:?}");
        eng.execute_in_session(&mut admin, "ALTER DATABASE alvo_kill SET SINGLE_USER WITH ROLLBACK IMMEDIATE").unwrap();
        assert!(kills.has_changed().unwrap(), "a conexão dona deve ser acordada");
        assert!(!eng.diag.has_session(held.session_id as i32));
        // Enquanto a conexão encerrada não termina, o DROP continua recusado (após a espera limitada).
        assert!(eng.diag.killed_in_database("alvo_kill"));
        eng.close_session(&mut held);
        assert!(!eng.diag.killed_in_database("alvo_kill"));
        eng.execute_in_session(&mut admin, "DROP DATABASE alvo_kill").unwrap();
        eng.close_session(&mut admin);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pivot_and_unpivot_over_physical_and_schema_qualified_tables() {
        let dir = temp_engine_dir("pivot_physical");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE SCHEMA sales").unwrap();
        eng.execute("CREATE TABLE dbo.Sales(Region VARCHAR(20), Quarter VARCHAR(10), Amount INT)").unwrap();
        eng.execute(
            "INSERT INTO dbo.Sales VALUES ('North','Q1',100),('North','Q2',150),('South','Q1',200),('South','Q2',50),('North','Q1',25)",
        )
        .unwrap();
        eng.execute("CREATE TABLE sales.Metrics(Region VARCHAR(20), Quarter VARCHAR(10), Amount INT)").unwrap();
        eng.execute("INSERT INTO sales.Metrics VALUES ('East','Q1',10),('East','Q2',40)").unwrap();

        let expected = vec![vec!["North", "125", "150"], vec!["South", "200", "50"]];
        // Unqualified physical table
        let r1 = eng
            .execute("SELECT Region, [Q1], [Q2] FROM Sales PIVOT (SUM(Amount) FOR Quarter IN ([Q1], [Q2])) AS p ORDER BY Region")
            .unwrap();
        assert_eq!(r1.rows, expected);

        // Schema-qualified physical table
        let r2 = eng
            .execute("SELECT Region, [Q1], [Q2] FROM dbo.Sales PIVOT (SUM(Amount) FOR Quarter IN ([Q1], [Q2])) AS p ORDER BY Region")
            .unwrap();
        assert_eq!(r2.rows, expected);

        // Non-dbo bracketed schema-qualified table with alias
        let r3 = eng
            .execute("SELECT Region, [Q1], [Q2] FROM [sales].[Metrics] AS m PIVOT (SUM(Amount) FOR Quarter IN ([Q1], [Q2])) AS p ORDER BY Region")
            .unwrap();
        assert_eq!(r3.rows, vec![vec!["East", "10", "40"]]);

        // Derived table with SELECT *
        let r4 = eng
            .execute("SELECT Region, [Q1], [Q2] FROM (SELECT * FROM dbo.Sales) AS s PIVOT (SUM(Amount) FOR Quarter IN ([Q1], [Q2])) AS p ORDER BY Region")
            .unwrap();
        assert_eq!(r4.rows, expected);

        // UNPIVOT over physical table
        eng.execute("CREATE TABLE dbo.WideSales(Region VARCHAR(20), Q1 INT, Q2 INT); INSERT INTO dbo.WideSales VALUES ('North', 125, 150)").unwrap();
        let r5 = eng
            .execute("SELECT Region, Quarter, Amount FROM dbo.WideSales UNPIVOT (Amount FOR Quarter IN (Q1, Q2)) AS u ORDER BY Quarter")
            .unwrap();
        assert_eq!(r5.rows, vec![vec!["North", "Q1", "125"], vec!["North", "Q2", "150"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sp_rename_concurrent_ddl_atomic_no_race() {
        let dir = temp_engine_dir("sp_rename_concurrent");
        let eng = Arc::new(Engine::open(dir.clone()).unwrap());
        {
            let mut s = eng.new_session();
            eng.execute_in_session_strict(&mut s, "CREATE DATABASE db_race").unwrap();
            eng.execute_in_session_strict(&mut s, "CREATE DATABASE db_other").unwrap();
            eng.execute_in_session_strict(
                &mut s,
                "USE db_race; CREATE TABLE t_race_a(id INT PRIMARY KEY, v INT); INSERT INTO t_race_a VALUES (1, 10), (2, 20)",
            )
            .unwrap();
            eng.close_session(&mut s);
        }

        let e1 = Arc::clone(&eng);
        let t1 = std::thread::spawn(move || {
            let mut s = e1.new_session();
            e1.execute_in_session_strict(&mut s, "USE db_race").unwrap();
            for _ in 0..8 {
                e1.execute_in_session_strict(&mut s, "EXEC sp_rename 't_race_a', 't_race_b'").unwrap();
                e1.execute_in_session_strict(&mut s, "EXEC sp_rename 't_race_b', 't_race_a'").unwrap();
                e1.execute_in_session_strict(
                    &mut s,
                    "BEGIN TRAN; EXEC sp_rename 't_race_a', 't_race_rb'; ROLLBACK",
                )
                .unwrap();
            }
            e1.close_session(&mut s);
        });

        let e2 = Arc::clone(&eng);
        let t2 = std::thread::spawn(move || {
            let mut s = e2.new_session();
            for i in 0..16 {
                e2.execute_in_session_strict(&mut s, "USE db_other").unwrap();
                let sql = format!("CREATE TABLE t_other_{}(x INT); DROP TABLE t_other_{}", i, i);
                e2.execute_in_session_strict(&mut s, &sql).unwrap();
            }
            e2.close_session(&mut s);
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let mut check_s = eng.new_session();
        eng.execute_in_session_strict(&mut check_s, "USE db_race").unwrap();
        let r = eng
            .execute_in_session_strict(&mut check_s, "SELECT id, v FROM t_race_a ORDER BY id")
            .unwrap();
        assert_eq!(r.rows, vec![vec!["1", "10"], vec!["2", "20"]]);
        // PK must still be enforced after renames
        assert!(eng
            .execute_in_session_strict(&mut check_s, "INSERT INTO t_race_a VALUES (1, 99)")
            .is_err());
        eng.close_session(&mut check_s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_transactional_ddl_wal_crash_recovery_create_and_drop_table() {
        let dir = temp_engine_dir("ddl_wal_recovery");
        // Phase 1: commit a base table, then simulate a crash during an uncommitted CREATE TABLE + uncommitted DROP TABLE
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            eng.execute("CREATE TABLE keep_me(id INT PRIMARY KEY, v INT); INSERT INTO keep_me VALUES (1, 100), (2, 200)").unwrap();
            eng.execute("BEGIN TRAN; CREATE TABLE committed_ddl(id INT); INSERT INTO committed_ddl VALUES (7); COMMIT").unwrap();

            // Start explicit transaction, perform CREATE TABLE + INSERT + DROP TABLE, then drop engine WITHOUT COMMIT or ROLLBACK (simulated crash!)
            eng.execute("BEGIN TRAN").unwrap();
            eng.execute("CREATE TABLE ghost_tbl(id INT PRIMARY KEY, v INT)").unwrap();
            eng.execute("INSERT INTO ghost_tbl VALUES (9, 900)").unwrap();
            eng.execute("DROP TABLE keep_me").unwrap();
            // Flush storage + WAL without committing or aborting (simulating crash before COMMIT)
            eng.catalog.lock().unwrap().storage().checkpoint().unwrap();
            eng.wal.lock().unwrap().flush().unwrap();
        }

        // Phase 2: Reopen engine -> WAL crash recovery must:
        // - undo uncommitted CREATE TABLE ghost_tbl (table must NOT exist)
        // - undo uncommitted DROP TABLE keep_me (table + rows + PK must be restored!)
        // - keep committed_ddl intact
        {
            let mut eng = Engine::open(dir.clone()).unwrap();
            assert!(
                eng.execute("SELECT * FROM ghost_tbl").is_err(),
                "uncommitted CREATE TABLE ghost_tbl should be rolled back by WAL recovery"
            );
            let keep = eng
                .execute("SELECT id, v FROM keep_me ORDER BY id")
                .unwrap();
            assert_eq!(keep.rows, vec![vec!["1", "100"], vec!["2", "200"]]);
            // PK on restored keep_me must still be enforced
            assert!(eng.execute("INSERT INTO keep_me VALUES (1, 999)").is_err());

            let comm = eng.execute("SELECT id FROM committed_ddl").unwrap();
            assert_eq!(comm.rows, vec![vec!["7"]]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_section14_on_update_referential_actions() {
        let dir = temp_engine_dir("sec14_on_update");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // 1. ON UPDATE CASCADE (including 2-level cascade Grandparent -> Parent -> Child + ROLLBACK)
        eng.execute(
            "CREATE TABLE gp(id INT PRIMARY KEY); \
             CREATE TABLE p_cas(id INT PRIMARY KEY, gpid INT REFERENCES gp(id) ON UPDATE CASCADE); \
             CREATE TABLE c_cas(id INT PRIMARY KEY, pid INT REFERENCES p_cas(id) ON UPDATE CASCADE); \
             INSERT INTO gp VALUES (1); \
             INSERT INTO p_cas VALUES (10, 1); \
             INSERT INTO c_cas VALUES (100, 10);",
        )
        .unwrap();
        eng.execute("UPDATE gp SET id = 2 WHERE id = 1").unwrap();
        assert_eq!(eng.execute("SELECT gpid FROM p_cas").unwrap().rows, vec![vec!["2"]]);
        eng.execute("UPDATE p_cas SET id = 20 WHERE id = 10").unwrap();
        assert_eq!(eng.execute("SELECT pid FROM c_cas").unwrap().rows, vec![vec!["20"]]);
        // ROLLBACK undoes both parent and cascaded child update
        eng.execute("BEGIN TRAN; UPDATE p_cas SET id = 30 WHERE id = 20; ROLLBACK").unwrap();
        assert_eq!(eng.execute("SELECT id FROM p_cas").unwrap().rows, vec![vec!["20"]]);
        assert_eq!(eng.execute("SELECT pid FROM c_cas").unwrap().rows, vec![vec!["20"]]);

        // 2. ON UPDATE SET NULL
        eng.execute(
            "CREATE TABLE p_null(id INT PRIMARY KEY); \
             CREATE TABLE c_null(id INT PRIMARY KEY, pid INT NULL REFERENCES p_null(id) ON UPDATE SET NULL); \
             INSERT INTO p_null VALUES (1); \
             INSERT INTO c_null VALUES (10, 1);",
        )
        .unwrap();
        eng.execute("UPDATE p_null SET id = 2 WHERE id = 1").unwrap();
        assert_eq!(eng.execute("SELECT pid FROM c_null").unwrap().rows, vec![vec!["NULL"]]);

        // 3. ON UPDATE SET DEFAULT
        eng.execute(
            "CREATE TABLE p_def(id INT PRIMARY KEY); \
             CREATE TABLE c_def(id INT PRIMARY KEY, pid INT DEFAULT 0 REFERENCES p_def(id) ON UPDATE SET DEFAULT); \
             INSERT INTO p_def VALUES (0), (1); \
             INSERT INTO c_def VALUES (10, 1);",
        )
        .unwrap();
        eng.execute("UPDATE p_def SET id = 2 WHERE id = 1").unwrap();
        assert_eq!(eng.execute("SELECT pid FROM c_def").unwrap().rows, vec![vec!["0"]]);

        // 4. ON UPDATE NO ACTION (error 547 + parent row remains unchanged)
        eng.execute(
            "CREATE TABLE p_noact(id INT PRIMARY KEY); \
             CREATE TABLE c_noact(id INT PRIMARY KEY, pid INT REFERENCES p_noact(id) ON UPDATE NO ACTION); \
             INSERT INTO p_noact VALUES (1); \
             INSERT INTO c_noact VALUES (10, 1);",
        )
        .unwrap();
        let mut s = eng.new_session();
        let err = eng
            .execute_in_session_strict(&mut s, "UPDATE p_noact SET id = 2 WHERE id = 1")
            .unwrap_err();
        assert!(
            matches!(err, CasError::Sql { number: 547, .. }),
            "expected SQL error 547 for ON UPDATE NO ACTION, got {:?}",
            err
        );
        assert_eq!(eng.execute("SELECT id FROM p_noact").unwrap().rows, vec![vec!["1"]]);
        assert_eq!(eng.execute("SELECT pid FROM c_noact").unwrap().rows, vec![vec!["1"]]);
        eng.close_session(&mut s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_section14_alter_schema_transfer() {
        let dir = temp_engine_dir("sec14_alter_schema");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE SCHEMA s2").unwrap();
        eng.execute("CREATE TABLE dbo.moved_tbl(id INT PRIMARY KEY, v VARCHAR(20)); INSERT INTO dbo.moved_tbl VALUES (1, 'a'), (2, 'b')").unwrap();
        eng.execute("CREATE VIEW dbo.moved_view AS SELECT 42 AS n").unwrap();
        eng.execute("CREATE PROCEDURE dbo.moved_proc AS SELECT 99 AS r").unwrap();

        eng.execute("ALTER SCHEMA s2 TRANSFER dbo.moved_tbl").unwrap();
        eng.execute("ALTER SCHEMA s2 TRANSFER dbo.moved_view").unwrap();
        eng.execute("ALTER SCHEMA s2 TRANSFER dbo.moved_proc").unwrap();

        assert_eq!(
            eng.execute("SELECT id, v FROM s2.moved_tbl ORDER BY id").unwrap().rows,
            vec![vec!["1", "a"], vec!["2", "b"]]
        );
        // PK still enforced after schema transfer
        assert!(eng.execute("INSERT INTO s2.moved_tbl VALUES (1, 'dup')").is_err());
        // Old schema location no longer exists
        assert!(eng.execute("SELECT * FROM dbo.moved_tbl").is_err());
        assert_eq!(eng.execute("SELECT n FROM s2.moved_view").unwrap().rows, vec![vec!["42"]]);
        assert_eq!(eng.execute("EXEC s2.moved_proc").unwrap().rows, vec![vec!["99"]]);

        // Transactional rollback of ALTER SCHEMA TRANSFER
        eng.execute("BEGIN TRAN; ALTER SCHEMA dbo TRANSFER s2.moved_tbl; ROLLBACK").unwrap();
        assert_eq!(
            eng.execute("SELECT COUNT(*) FROM s2.moved_tbl").unwrap().rows,
            vec![vec!["2"]]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_section14_set_textsize_and_at_at_textsize() {
        let dir = temp_engine_dir("sec14_textsize");
        let mut eng = Engine::open(dir.clone()).unwrap();

        assert_eq!(eng.execute("SELECT @@TEXTSIZE").unwrap().rows, vec![vec!["2147483647"]]);
        eng.execute("SET TEXTSIZE 8192").unwrap();
        assert_eq!(eng.execute("SELECT @@TEXTSIZE").unwrap().rows, vec![vec!["8192"]]);
        let uo = eng.execute("DBCC USEROPTIONS").unwrap();
        assert!(
            uo.rows.iter().any(|r| r[0] == "textsize" && r[1] == "8192"),
            "expected textsize=8192 in DBCC USEROPTIONS, got {:?}",
            uo.rows
        );
        eng.execute("SET TEXTSIZE 0").unwrap();
        assert_eq!(eng.execute("SELECT @@TEXTSIZE").unwrap().rows, vec![vec!["4096"]]);
        eng.execute("SET TEXTSIZE -1").unwrap();
        assert_eq!(eng.execute("SELECT @@TEXTSIZE").unwrap().rows, vec![vec!["2147483647"]]);

        // Procedure scope does not leak SET TEXTSIZE
        eng.execute("CREATE PROCEDURE p_ts AS BEGIN SET TEXTSIZE 1024; SELECT @@TEXTSIZE; END").unwrap();
        let r = eng.execute("EXEC p_ts").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_string_repr(), "1024");
        assert_eq!(eng.execute("SELECT @@TEXTSIZE").unwrap().rows, vec![vec!["2147483647"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_section14_drop_master_key_and_close_all_symmetric_keys() {
        let dir = temp_engine_dir("sec14_crypto");
        let eng = Engine::open(dir.clone()).unwrap();
        let mut sa = eng.new_session();

        eng.execute_in_session_strict(
            &mut sa,
            "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Mk!StrongPass2026'",
        )
        .unwrap();
        eng.execute_in_session_strict(
            &mut sa,
            "CREATE SYMMETRIC KEY sk1 WITH ALGORITHM = AES_256 ENCRYPTION BY PASSWORD = 'Mk!StrongPass2026'",
        )
        .unwrap();
        eng.execute_in_session_strict(
            &mut sa,
            "CREATE SYMMETRIC KEY sk2 WITH ALGORITHM = AES_256 ENCRYPTION BY PASSWORD = 'Mk!StrongPass2026'",
        )
        .unwrap();
        eng.execute_in_session_strict(
            &mut sa,
            "OPEN SYMMETRIC KEY sk1 DECRYPTION BY PASSWORD = 'Mk!StrongPass2026'; \
             OPEN SYMMETRIC KEY sk2 DECRYPTION BY PASSWORD = 'Mk!StrongPass2026'",
        )
        .unwrap();

        // CLOSE ALL SYMMETRIC KEYS closes both open keys cleanly
        eng.execute_in_session_strict(&mut sa, "CLOSE ALL SYMMETRIC KEYS").unwrap();
        let close_err = eng
            .execute_in_session_strict(&mut sa, "CLOSE SYMMETRIC KEY sk1")
            .unwrap_err();
        assert!(matches!(close_err, CasError::Sql { number: 15315, .. }));
        // Idempotent when no keys are open
        eng.execute_in_session_strict(&mut sa, "CLOSE ALL SYMMETRIC KEYS").unwrap();

        // DROP MASTER KEY must fail with 15580 while symmetric keys depend on it
        let dep_err = eng
            .execute_in_session_strict(&mut sa, "DROP MASTER KEY")
            .unwrap_err();
        assert!(
            matches!(dep_err, CasError::Sql { number: 15580, .. }),
            "expected SQL error 15580, got {:?}",
            dep_err
        );

        // Drop dependent keys, then DROP MASTER KEY succeeds
        eng.execute_in_session_strict(&mut sa, "DROP SYMMETRIC KEY sk1; DROP SYMMETRIC KEY sk2").unwrap();
        eng.execute_in_session_strict(&mut sa, "DROP MASTER KEY").unwrap();

        // Dropping again fails cleanly with 15581
        let miss_err = eng
            .execute_in_session_strict(&mut sa, "DROP MASTER KEY")
            .unwrap_err();
        assert!(matches!(miss_err, CasError::Sql { number: 15581, .. }));

        eng.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_section14_checkpoint_server_roles_and_is_distinct_from() {
        let dir = temp_engine_dir("sec14_partb");
        let mut eng = Engine::open(dir.clone()).unwrap();

        // 1. CHECKPOINT and CHECKPOINT <duration>
        eng.execute("CREATE TABLE ck_t(id INT); INSERT INTO ck_t VALUES (1)").unwrap();
        eng.execute("CHECKPOINT").unwrap();
        eng.execute("CHECKPOINT 10").unwrap();

        // 2. CREATE / ALTER / DROP SERVER ROLE
        eng.execute("CREATE LOGIN sr_u1 WITH PASSWORD = 'StrongSr!2026'").unwrap();
        eng.execute("CREATE SERVER ROLE app_admins").unwrap();
        eng.execute("ALTER SERVER ROLE app_admins ADD MEMBER sr_u1").unwrap();
        assert_eq!(
            eng.execute("SELECT IS_SRVROLEMEMBER('app_admins', 'sr_u1')").unwrap().rows,
            vec![vec!["1"]]
        );
        // Non-empty server role cannot be dropped (15144)
        let mut sa = eng.new_session();
        let non_empty = eng
            .execute_in_session_strict(&mut sa, "DROP SERVER ROLE app_admins")
            .unwrap_err();
        assert!(
            matches!(non_empty, CasError::Sql { number: 15144, .. }),
            "expected 15144, got {:?}",
            non_empty
        );
        // Rename via ALTER SERVER ROLE ... WITH NAME = ...
        eng.execute("ALTER SERVER ROLE app_admins WITH NAME = app_ops").unwrap();
        assert_eq!(
            eng.execute("SELECT IS_SRVROLEMEMBER('app_ops', 'sr_u1')").unwrap().rows,
            vec![vec!["1"]]
        );
        eng.execute("ALTER SERVER ROLE app_ops DROP MEMBER sr_u1").unwrap();
        eng.execute("DROP SERVER ROLE app_ops").unwrap();
        assert_eq!(
            eng.execute("SELECT COUNT(*) FROM sys.server_principals WHERE name = 'app_ops'")
                .unwrap()
                .rows,
            vec![vec!["0"]]
        );

        // Non-privileged login denied CHECKPOINT (262) and CREATE SERVER ROLE (262)
        let mut u1 = eng.new_session();
        u1.login_name = "sr_u1".to_string();
        assert!(matches!(
            eng.execute_in_session_strict(&mut u1, "CHECKPOINT"),
            Err(CasError::Sql { number: 262, .. })
        ));
        assert!(matches!(
            eng.execute_in_session_strict(&mut u1, "CREATE SERVER ROLE denied_role"),
            Err(CasError::Sql { number: 262, .. })
        ));
        eng.close_session(&mut u1);
        eng.close_session(&mut sa);

        // 3. IS [NOT] DISTINCT FROM (strict 2VL semantics)
        eng.execute("CREATE TABLE df_t(id INT, a INT, b INT); INSERT INTO df_t VALUES (1, NULL, NULL), (2, NULL, 5), (3, 5, 5), (4, 5, 6)").unwrap();
        assert_eq!(
            eng.execute("SELECT id FROM df_t WHERE a IS DISTINCT FROM b ORDER BY id").unwrap().rows,
            vec![vec!["2"], vec!["4"]]
        );
        assert_eq!(
            eng.execute("SELECT id FROM df_t WHERE a IS NOT DISTINCT FROM b ORDER BY id").unwrap().rows,
            vec![vec!["1"], vec!["3"]]
        );
        assert_eq!(
            eng.execute(
                "SELECT CASE WHEN NULL IS NOT DISTINCT FROM NULL THEN 1 ELSE 0 END, \
                        CASE WHEN NULL IS DISTINCT FROM NULL THEN 1 ELSE 0 END, \
                        CASE WHEN NULL IS DISTINCT FROM 1 THEN 1 ELSE 0 END, \
                        CASE WHEN 'abc' IS NOT DISTINCT FROM 'ABC' THEN 1 ELSE 0 END"
            )
            .unwrap()
            .rows,
            vec![vec!["1", "0", "1", "1"]]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SSMS "Propriedades do Servidor": consultas e comandos do SMO que falhavam (erros 208/2812/15123/102).
    #[test]
    fn test_ssms_server_properties_smo_contract() {
        let dir = temp_engine_dir("srvprops");
        let mut eng = Engine::open(dir.clone()).unwrap();
        // Processadores: AffinityInfo (2 = AUTO) e as DMVs de NUMA
        let r = eng.execute("SELECT inf.affinity_type FROM sys.dm_os_memory_nodes mnd JOIN sys.dm_os_nodes nd ON nd.memory_node_id = mnd.memory_node_id JOIN sys.dm_os_sys_info inf ON 1=1").unwrap();
        assert_eq!(r.rows, vec![vec!["2"]]);
        eng.execute("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = 0").unwrap();
        assert_eq!(eng.execute("SELECT affinity_type_desc FROM sys.dm_os_sys_info").unwrap().rows, vec![vec!["MANUAL"]]);
        eng.execute("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = AUTO").unwrap();
        // Memoria/Avancado: o SMO so liga 'show advanced options' quando is_advanced = 1
        let r = eng.execute("SELECT is_advanced FROM sys.configurations WHERE configuration_id IN (1544, 518) ORDER BY configuration_id").unwrap();
        assert_eq!(r.rows, vec![vec!["0"], vec!["1"]]);
        // Avancado: idiomas e full-text
        assert_eq!(eng.execute("SELECT langid FROM sys.syslanguages WHERE alias = 'Brazilian'").unwrap().rows, vec![vec!["27"]]);
        eng.execute("EXEC master.dbo.sp_fulltext_service @action=N'upgrade_option', @value=1").unwrap();
        assert_eq!(eng.execute("SELECT FULLTEXTSERVICEPROPERTY('UpgradeOption')").unwrap().rows, vec![vec!["1"]]);
        // Permissoes: todas as permissoes de servidor do SQL Server
        eng.execute("CREATE LOGIN u_srvprops WITH PASSWORD = 'StrongUser!2026'").unwrap();
        eng.execute("GRANT ADMINISTER BULK OPERATIONS TO [u_srvprops]; DENY SHUTDOWN TO [u_srvprops]").unwrap();
        let r = eng.execute("SELECT p.type, p.state_desc FROM sys.server_permissions p JOIN sys.server_principals s ON s.principal_id = p.grantee_principal_id WHERE s.name = 'u_srvprops' AND p.type <> 'COSQ' ORDER BY p.type").unwrap();
        assert_eq!(r.rows, vec![vec!["ADBO", "GRANT"], vec!["SHDN", "DENY"]]);
        // Script > Trabalho: perfil do usuario (sysadmin = 7)
        assert_eq!(eng.execute("exec master.dbo.sp_MSdbuserpriv N'serv'").unwrap().rows, vec![vec!["7"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SSMS "Anexar" (SMO Server/PrimaryFile) le Rows[0] de DBCC CHECKPRIMARYFILE via INSERT #t EXEC;
    /// so sysadmin pode ler arquivos do servidor.
    #[test]
    fn test_dbcc_checkprimaryfile_smo_shape_and_sysadmin_only() {
        let dir = temp_engine_dir("checkprimaryfile");
        let mut eng = Engine::open(dir.clone()).unwrap();
        let junk = dir.join("junk.mdf");
        std::fs::write(&junk, vec![0u8; 12 * 8192]).unwrap();
        let j = junk.display().to_string();

        let r = eng.execute(&format!("DBCC CHECKPRIMARYFILE (N'{j}', 0)")).unwrap();
        assert_eq!(r.rows, vec![vec!["0"]], "nao-MDF: IsMDF = 0");
        let e = eng.execute(&format!("DBCC CHECKPRIMARYFILE (N'{j}', 2)")).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 5171, .. }), "{e:?}");
        let e = eng.execute(&format!("DBCC CHECKPRIMARYFILE (N'{j}x', 2)")).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 5120, .. }), "{e:?}");

        eng.execute("CREATE LOGIN u_cpf WITH PASSWORD = 'StrongUser!2026'").unwrap();
        let mut s = eng.new_session();
        s.login_name = "u_cpf".to_string();
        let e = eng.execute_in_session_strict(&mut s, &format!("DBCC CHECKPRIMARYFILE (N'{j}', 0)")).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 2571, .. }), "{e:?}");
        eng.close_session(&mut s);

        if let Ok(fx) = std::env::var("CASSQL_MDF_FIXTURES") {
            let mdf = std::path::Path::new(&fx).join("NG_Fiscal.mdf").display().to_string();
            let r = eng
                .execute(&format!(
                    "declare @command nvarchar(300) = 'dbcc checkprimaryfile (N''{mdf}'' , 2)'
                     create table #p(property sql_variant NULL, value sql_variant NULL)
                     insert #p exec (@command)
                     select p.value from #p p"
                ))
                .unwrap();
            assert_eq!(r.rows, vec![vec!["NG_Fiscal"], vec!["896"], vec!["872468488"]]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
