mod attach;
pub mod broker;
pub mod change_set;
mod clr;
pub mod ledger;
pub mod eval;
pub mod procedural;
pub use broker::raft as broker_raft;
pub use clr::raft as clr_raft;
pub use ledger::verify as ledger_verify;
pub mod query;
mod query_store;
pub mod sec; // SEC

use crate::eval::{
    apply_assign_op, data_type_to_string, eval_bool, eval_expr, eval_predicate, expr_to_sql,
    parse_sql_type_str, preprocess_sql, preprocess_sql_with_catalog, resolve_object_with_synonym,
    sql_value_eq_for_grouping, sql_value_group_key, ColumnBinding, RowContext, exact_type, unicode_type,
};
use crate::query::{eval_from_and_where, execute_query_top, execute_query_with_outer, QueryExecOutcome};
use cassql_admin::AdminManager;
use cassql_agent::AgentManager;
use cassql_auth::{AuthManager, PermClass, PermissionFate}; // SEC: Permission/FromStr/AlterRoleAction/PermissionAction passaram para sec.rs
use cassql_backup::{
    backup_database, restore_filelistonly, restore_headeronly,
    restore_labelonly, BackupOptions, BackupType, RecoveryMode, RestoreOptions,
};
use cassql_catalog::{
    reconcile_indexes, table_label, CatalogManager, ColumnMeta, ConstraintKind, ConstraintMeta, DatabaseState, FunctionKind,
    FunctionMeta, IndexCatalogMeta, IndexColumnMeta, ParamMeta, ProcedureMeta, RecoveryModel,
    ReferentialAction as CatRefAction, SequenceMeta, TableMeta, TriggerEvent as CatTriggerEvent,
    TriggerMeta, TriggerTiming as CatTriggerTiming, UserTypeMeta, DEFAULT_COLLATION,
};
use cassql_core::{CasError, CasResult, IsolationLevel, TxnId};
use cassql_diag::{DiagnosticsRegistry, RequestInfo, SessionInfo};
use cassql_sql_lexer::{tokenize_spanned, Token};
use cassql_sql_parser::{
    parse_sql, AlterTableAction, Assignment, BackupKind,
    BackupOption, BinOp, ColumnConstraint, ColumnDef as AstColumnDef, Cte, DataType as AstDataType, Expr, FunctionReturn,
    InsertSource, Literal, MergeClause, MergeMatchedAction, ObjectName, OrderByExpr, OutputClause,
    ProcParam, ReferentialAction as AstRefAction, RestoreKind, RestoreOption,
    SelectItem, SetExpr, Statement, TableConstraint, TableFactor, TableWithJoins, TopClause,
    TriggerEvent as AstTriggerEvent, TriggerTiming as AstTriggerTiming, UnaryOp,
};
use cassql_storage::{readable, IndexKind, IndexMeta as StorageIndexMeta, RowId};
use cassql_txn::{uncommittable_txn_error, LockMode, LockResource, TxnManager, UndoEntry, XactState};
use cassql_types::{implicit_convert, Collation, SqlBool, SqlType, SqlValue};
use cassql_wal::{RecoveryEngine, WalManager, WalRecord, WalRecordType};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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
    column_collations: Vec<Collation>,
    filter: IndexFilter,
    unique: bool,
    keys: HashMap<Vec<u8>, RowId>,
}

fn perf_key_bytes(vals: &[SqlValue], idxs: &[usize], collation: Collation) -> Vec<u8> {
    perf_key_bytes_collated(vals, idxs, collation, &[])
}

fn perf_key_bytes_collated(vals: &[SqlValue], idxs: &[usize], collation: Collation, column_collations: &[Collation]) -> Vec<u8> {
    let t: Vec<SqlValue> = idxs
        .iter()
        .map(|&i| vals.get(i).cloned().unwrap_or(SqlValue::Null))
        .collect();
    index_key_bytes(&t, collation, column_collations)
}

fn index_key_bytes(values: &[SqlValue], collation: Collation, column_collations: &[Collation]) -> Vec<u8> {
    if column_collations.is_empty() { sql_value_group_key(values, collation) }
    else { eval::sql_value_group_key_multi(values, column_collations, collation) }
}

fn perf_key_id(sk: &str, cols: &[usize], collation: Collation, column_collations: &[Collation], unique: bool, filter: &IndexFilter) -> String {
    format!("{}|{:?}|{:?}|{:?}|{}|{:?}", sk, cols, collation, column_collations, unique, filter)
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
    perf_key_exists_collated(engine, sk, cols, (collation, &[]), tuple, unique, ignore, &IndexFilter::default())
}

#[allow(clippy::too_many_arguments)]
fn perf_key_exists_collated(
    engine: &Engine, sk: &str, cols: &[usize], (collation, column_collations): (Collation, &[Collation]),
    tuple: &[SqlValue], unique: bool, ignore: Option<RowId>, filter: &IndexFilter,
) -> CasResult<bool> {
    // ponytail: ordem de locks: nunca segura `perf_keys` junto com o catalogo (os dois lados soltam um antes do outro).
    let id = perf_key_id(sk, cols, collation, column_collations, unique, filter);
    let ver = engine.catalog.lock().unwrap().storage_ref().table_version(sk);
    let k = index_key_bytes(tuple, collation, column_collations);
    {
        let cache = engine.perf_keys.lock().unwrap();
        if let Some(e) = cache.get(&id) {
            if e.version == ver {
                return Ok(e.keys.get(&k).is_some_and(|&r| Some(r) != ignore));
            }
        }
    }
    // construir (O(tabela), uma vez por mudanca externa) sem segurar `perf_keys`
    let (keys, unique, version) = {
        let cat = engine.catalog.lock().unwrap();
        let (mut keys, mut rows): (HashMap<Vec<u8>, RowId>, usize) = (HashMap::new(), 0);
        cat.storage_ref().for_each_row(sk, |rid, raw| {
            let vals: Vec<SqlValue> = serde_json::from_slice(raw).unwrap_or_default();
            if filter.includes(&vals) {
                keys.entry(perf_key_bytes_collated(&vals, cols, collation, column_collations)).or_insert(rid);
                rows += 1;
            }
            Ok(())
        })?;
        // Repetidas de versão anterior: tirar a chave de uma linha esconderia as outras.
        let unique = unique && keys.len() == rows;
        (keys, unique, cat.storage_ref().table_version(sk))
    };
    let hit = keys.get(&k).is_some_and(|&r| Some(r) != ignore);
    let mut cache = engine.perf_keys.lock().unwrap();
    if cache.len() > 256 {
        cache.clear();
    }
    cache.insert(
        id,
        KeySet { version, table: sk.to_string(), cols: cols.to_vec(), collation, column_collations: column_collations.to_vec(), filter: filter.clone(), unique, keys },
    );
    Ok(hit)
}

/// PERF: apos INSERT proprio (versao `v_before` -> `v_after`): acrescenta a chave nos conjuntos em dia.
fn perf_keys_after_insert(engine: &Engine, sk: &str, v_before: u64, v_after: u64, vals: &[SqlValue], rid: RowId) {
    let mut cache = engine.perf_keys.lock().unwrap();
    for e in cache.values_mut() {
        if e.table == sk && e.version == v_before {
            if e.filter.includes(vals) {
                e.keys.entry(perf_key_bytes_collated(vals, &e.cols, e.collation, &e.column_collations)).or_insert(rid);
            }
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
            if e.filter.includes(old_vals) {
                let ok = perf_key_bytes_collated(old_vals, &e.cols, e.collation, &e.column_collations);
                if e.keys.get(&ok) == Some(&old_rid) { e.keys.remove(&ok); }
            }
            if e.filter.includes(new_vals) {
                e.keys.insert(perf_key_bytes_collated(new_vals, &e.cols, e.collation, &e.column_collations), new_rid);
            }
            e.version = v_after;
        }
    }
}

/// PERF: apos DELETE proprio (mesma regra do UPDATE).
fn perf_keys_after_delete(engine: &Engine, sk: &str, v_before: u64, v_after: u64, old_vals: &[SqlValue], rid: RowId) {
    let mut cache = engine.perf_keys.lock().unwrap();
    for e in cache.values_mut() {
        if e.table == sk && e.version == v_before && e.unique {
            if e.filter.includes(old_vals) {
                let ok = perf_key_bytes_collated(old_vals, &e.cols, e.collation, &e.column_collations);
                if e.keys.get(&ok) == Some(&rid) { e.keys.remove(&ok); }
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

/// Transação dos registros que a própria recuperação grava. Nunca é confirmada: se a recuperação cair, a seguinte desfaz o que
/// esta pôs em lugar novo e recomeça.
const RECOVERY_TXN: u64 = u64::MAX;

/// Conteúdo final de cada linha citada no WAL. Redo e undo só o calculam; `finish` grava cada página uma vez. O resultado não
/// depende da versão das páginas no disco, e por isso a recuperação interrompida em qualquer ponto pode ser refeita.
#[derive(Default)]
struct RecIdx {
    rows: BTreeMap<String, BTreeMap<RowId, Option<Vec<u8>>>>,
    /// Tabelas com índices a refazer, além das que têm linhas em `rows`.
    restored: BTreeSet<String>,
    // Daqui em diante, só para o WAL de versões anteriores: INSERT sem RowId e ROLLBACK parcial sem o lugar novo das linhas.
    // PERF: dados da linha -> RowIds, para não varrer a tabela a cada registro.
    tables: HashMap<String, HashMap<Vec<u8>, Vec<RowId>>>,
    // (tabela, linha) -> (copias ja no disco ao ver o primeiro registro, registros de redo vistos).
    redo_seen: HashMap<(String, Vec<u8>), (usize, usize)>,
    // (tabela, linha) -> registros que a alteraram ou excluíram.
    replaced: HashMap<(String, Vec<u8>), Vec<u64>>,
    missing: Vec<(String, Vec<u8>)>,
    unlogged_rollbacks: HashSet<u64>,
    // Linhas que o undo devolveu em outro lugar: os registros anteriores do WAL ainda apontam para o lugar antigo.
    moved: HashMap<RowId, RowId>,
}

impl RecIdx {
    fn new(records: &[WalRecord], unlogged_rollbacks: HashSet<u64>) -> Self {
        let mut idx = Self { unlogged_rollbacks, ..Default::default() };
        for rec in records {
            match &rec.rtype {
                WalRecordType::Insert { table, rid: Some(rid), .. } if rec.txn_id == RECOVERY_TXN => {
                    idx.rows.entry(table.clone()).or_default().insert(RowId::new(rid.0, rid.1), None);
                }
                WalRecordType::Update { table, before, .. } | WalRecordType::Relocate { table, before, .. }
                | WalRecordType::Delete { table, before, .. } => {
                    idx.replaced.entry((table.clone(), before.clone())).or_default().push(rec.lsn);
                }
                _ => {}
            }
        }
        idx
    }

    fn place(&self, mut rid: RowId) -> RowId {
        while let Some(new) = self.moved.get(&rid) {
            rid = *new;
        }
        rid
    }

    fn current(&self, cat: &CatalogManager, table: &str, rid: RowId) -> CasResult<Option<Vec<u8>>> {
        match self.rows.get(table).and_then(|rows| rows.get(&rid)) {
            Some(row) => Ok(row.clone()),
            None => cat.storage_ref().get_row(rid),
        }
    }

    fn set(&mut self, cat: &CatalogManager, table: &str, rid: RowId, row: Option<&[u8]>) -> CasResult<()> {
        if self.tables.contains_key(table) {
            let old = readable(self.current(cat, table, rid))?.flatten();
            let copies = self.tables.get_mut(table).unwrap();
            if let Some(places) = old.and_then(|old| copies.get_mut(&old)) {
                places.retain(|r| *r != rid);
            }
            if let Some(row) = row {
                copies.entry(row.to_vec()).or_default().push(rid);
            }
        }
        self.rows.entry(table.to_string()).or_default().insert(rid, row.map(<[u8]>::to_vec));
        Ok(())
    }

    fn copies(&mut self, cat: &CatalogManager, table: &str, data: &[u8]) -> CasResult<&[RowId]> {
        if !self.tables.contains_key(table) {
            let known = self.rows.get(table);
            let mut copies: HashMap<Vec<u8>, Vec<RowId>> = HashMap::new();
            for (rid, raw) in readable(cat.storage_ref().scan_readable_rows(table))?.unwrap_or_default().0 {
                if known.is_none_or(|rows| !rows.contains_key(&rid)) {
                    copies.entry(raw).or_default().push(rid);
                }
            }
            for (rid, raw) in known.into_iter().flatten().filter_map(|(rid, row)| Some((rid, row.as_ref()?))) {
                copies.entry(raw.clone()).or_default().push(*rid);
            }
            self.tables.insert(table.to_string(), copies);
        }
        Ok(self.tables[table].get(data).map_or(&[], Vec::as_slice))
    }

    /// Redo do INSERT sem RowId: o n-esimo registro de uma mesma linha so insere se havia menos de n copias no disco quando o
    /// redo comecou, e nunca a que outro registro já alterou ou excluiu depois.
    fn redo_needs_insert(&mut self, cat: &CatalogManager, table: &str, data: &[u8], lsn: u64) -> CasResult<bool> {
        let key = (table.to_string(), data.to_vec());
        if let Some(later) = self.replaced.get_mut(&key) {
            if let Some(i) = later.iter().position(|l| *l > lsn) {
                later.remove(i);
                return Ok(false);
            }
        }
        let on_disk = self.copies(cat, table, data)?.len();
        let e = self.redo_seen.entry(key).or_insert((on_disk, 0));
        e.1 += 1;
        Ok(e.1 > e.0)
    }

    /// Lugar da linha que `rec` deixou em `rid` com o conteúdo `after`. `None`: um ROLLBACK parcial de versão anterior a mudou
    /// de lugar sem registrar, e ela não foi encontrada.
    fn locate(&mut self, cat: &CatalogManager, rec: &WalRecord, table: &str, rid: RowId, before: &[u8], after: &[u8]) -> CasResult<Option<RowId>> {
        let rid = self.place(rid);
        if !self.unlogged_rollbacks.contains(&rec.txn_id)
            || readable(self.current(cat, table, rid))?.flatten().is_some_and(|row| row == before || row == after)
        {
            return Ok(Some(rid));
        }
        let found = self.copies(cat, table, after)?.iter().max().copied();
        self.moved.extend(found.map(|found| (rid, found)));
        Ok(found)
    }

    fn forget(&mut self, table: &str) {
        self.rows.remove(table);
        self.tables.remove(table);
    }

    /// `unreadable`: páginas que não chegaram inteiras ao disco.
    fn finish(&mut self, cat: &mut CatalogManager, wal: &mut WalManager, records: &[WalRecord], mut unreadable: BTreeSet<u64>) -> CasResult<()> {
        let mut rows = std::mem::take(&mut self.rows);
        let mut homeless = std::mem::take(&mut self.missing);
        let after_cut = records.iter().rposition(|rec| rec.rtype == WalRecordType::PartialCut).map_or(0, |i| i + 1);
        let mut rebuild = unreadable.clone();
        if after_cut != 0 {
            for pid in wal_page_references(&records[..after_cut])? {
                rebuild.remove(&pid);
            }
        }
        let since_cut = &records[after_cut..];
        for (pid, (table, slots)) in page_histories(since_cut, &rebuild) {
            let known = rows.entry(table.to_string()).or_default();
            for (slot, row) in slots {
                known.entry(RowId::new(pid, slot)).or_insert_with(|| row.map(<[u8]>::to_vec));
            }
            cat.storage().clear_page(pid)?;
            unreadable.remove(&pid);
        }
        if !unreadable.is_empty() && logs_every_place(since_cut) {
            // Linha grande que perdeu uma das páginas dela: a última imagem no WAL a refaz inteira.
            let last: BTreeMap<_, _> = since_cut.iter().flat_map(row_changes).map(|(table, rid, row)| ((table, rid), row)).collect();
            for ((table, rid), row) in last {
                if row.is_some() && !unreadable.contains(&rid.page_id) && cat.storage_ref().has_table(table)
                    && rows.get(table).is_none_or(|rows| !rows.contains_key(&rid)) && readable(cat.storage_ref().get_row(rid))?.is_none()
                {
                    rows.entry(table.to_string()).or_default().insert(rid, row.map(<[u8]>::to_vec));
                }
            }
        }
        for (table, rows) in rows.iter().filter(|(table, _)| cat.storage_ref().has_table(table)).collect::<Vec<_>>() {
            let mut pages: BTreeMap<u64, BTreeMap<u16, Option<&[u8]>>> = BTreeMap::new();
            for (rid, row) in rows {
                pages.entry(rid.page_id).or_default().insert(rid.slot_id, row.as_deref());
            }
            for (pid, slots) in &pages {
                if unreadable.contains(pid) {
                    cat.storage().list_page(table, *pid)?;
                    continue;
                }
                // Outra transação pode ter ocupado e confirmado o espaço que a linha tinha.
                let left_out = cat.storage().restore_wal_page(table, *pid, slots)?;
                homeless.extend(left_out.iter().filter_map(|slot| Some((table.clone(), slots[slot]?.to_vec()))));
            }
            self.restored.insert(table.clone());
        }
        // Só depois de todas as páginas, para não ocupar o slot de outra linha do WAL.
        for (table, data) in homeless {
            let last = cat.storage_ref().table_pages(&table).ok().and_then(|pages| pages.last().copied());
            if last.is_some_and(|pid| !unreadable.contains(&pid)) {
                let rid = cat.storage().insert_row_returning_id(&table, data.clone())?;
                // A linha só está no cache. Sem o registro no disco ela não pode chegar lá, nem quando a abertura falha: a próxima
                // recuperação não saberia tirá-la e a colocaria de novo.
                wal.append(RECOVERY_TXN, WalRecordType::Insert { table: table.clone(), data, rid: Some((rid.page_id, rid.slot_id)) })
                    .and_then(|_| wal.flush())?;
                self.restored.insert(table);
            }
        }
        for (key, page) in cat.storage().settle_unreadable_pages(unreadable)? {
            let table = table_label(cat, &key);
            tracing::error!(%table, page, "Página ilegível depois da queda, com linhas confirmadas que não estão no WAL. A leitura da tabela dá erro \
                até ela ser restaurada de um backup; as demais continuam disponíveis.");
            self.restored.insert(key);
        }
        cat.storage().rebuild_indexes_from_heap(Some(&self.restored))
    }
}

/// Lugares que o registro muda e o que deixa em cada um.
fn row_changes(rec: &WalRecord) -> Vec<(&str, RowId, Option<&[u8]>)> {
    match &rec.rtype {
        WalRecordType::Insert { table, data, rid: Some(rid) } => vec![(table, RowId::new(rid.0, rid.1), Some(data))],
        WalRecordType::Update { table, page_id, slot_id, after, .. } => vec![(table, RowId::new(*page_id, *slot_id), Some(after))],
        WalRecordType::Relocate { table, from_page_id, from_slot_id, to_page_id, to_slot_id, after, .. } =>
            vec![(table, RowId::new(*from_page_id, *from_slot_id), None), (table, RowId::new(*to_page_id, *to_slot_id), Some(after))],
        WalRecordType::Delete { table, page_id, slot_id, .. } => vec![(table, RowId::new(*page_id, *slot_id), None)],
        _ => Vec::new(),
    }
}

fn wal_page_references(records: &[WalRecord]) -> CasResult<BTreeSet<u64>> {
    let mut pages = BTreeSet::new();
    for record in records {
        pages.extend(row_changes(record).into_iter().map(|(_, rid, _)| rid.page_id));
        match &record.rtype {
            WalRecordType::DropTable { table } => {
                if let Some(payload) = decode_wal_ddl_payload(table) {
                    pages.extend(payload.rows.iter().map(|(page, _, _)| *page));
                } else if table.starts_with(WAL_DDL_SNAP_PREFIX) {
                    return Err(CasError::Storage("Registro DROP TABLE inválido no WAL".into()));
                }
            }
            WalRecordType::Clr { undo_lsn: 0, table } => {
                for (_, old, new) in serde_json::from_str::<Vec<RowRemap>>(table)? {
                    pages.extend([old.0, new.0]);
                }
            }
            _ => {}
        }
    }
    Ok(pages)
}

/// Versões anteriores não registravam o lugar do INSERT nem o undo; nelas o Abort não vem depois de um Checkpoint.
fn logs_every_place(records: &[WalRecord]) -> bool {
    !records.iter().any(|rec| matches!(rec.rtype, WalRecordType::Insert { rid: None, .. } | WalRecordType::RollbackTo { since: None, .. }))
        && !records.windows(2).any(|w| w[1].rtype == WalRecordType::Abort && w[0].rtype != WalRecordType::Checkpoint)
}

type PageHistory<'a> = (&'a str, BTreeMap<u16, Option<&'a [u8]>>);

/// Conteúdo das páginas de `wanted` cuja história inteira está no WAL: a primeira citação é a linha que criou o slot 0, nenhum
/// slot falta e eles não são reaproveitados. O undo também é registrado, e por isso basta repetir tudo na ordem.
fn page_histories<'a>(records: &'a [WalRecord], wanted: &BTreeSet<u64>) -> BTreeMap<u64, PageHistory<'a>> {
    let complete = logs_every_place(records);
    let mut pages: BTreeMap<u64, Option<PageHistory>> = BTreeMap::new();
    for rec in records.iter().filter(|_| !wanted.is_empty() && complete) {
        for (table, rid, row) in row_changes(rec).into_iter().filter(|(_, rid, _)| wanted.contains(&rid.page_id)) {
            let created = rid.slot_id == 0 && row.is_some() && !matches!(rec.rtype, WalRecordType::Update { .. });
            if let Some((_, slots)) = pages.entry(rid.page_id).or_insert_with(|| created.then(|| (table, BTreeMap::new()))) {
                slots.insert(rid.slot_id, row);
            }
        }
    }
    pages.into_iter()
        .filter_map(|(pid, page)| Some((pid, page?)))
        .filter(|(_, (_, slots))| slots.keys().copied().eq(0..slots.len() as u16))
        .collect()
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    pub output_types: HashMap<String, SqlType>,
    /// Posição, entre os parâmetros da chamada, de cada item de `output_params`; `None` se a chamada não o passou. O TDS a devolve em
    /// RETURNVALUE. Vazio nas procedures de sistema que não a informam.
    #[serde(default)]
    pub output_positions: Vec<Option<usize>>,
    pub db_changed_to: Option<String>,
    /// W4: ordem real dos eventos do lote (result sets, contagens de DML, erros não fatais).
    pub events: Vec<ExecEvent>,
}

/// Erro de statement (ou mensagem informativa 3621) entregue ao cliente sem abortar o lote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecError {
    pub number: i32,
    pub state: u8,
    pub severity: u8,
    pub message: String,
    pub procedure: String,
    pub line: i32,
}

/// Evento ordenado de um lote: `ResultSet(i)` indexa `ExecResult::result_sets`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
        CasError::Sql { number: 262, message } if message.starts_with("VIEW DATABASE PERFORMANCE STATE") => (262, 1, 14, message.clone()),
        CasError::Sql { number: number @ (12402 | 12403), message } => {
            let detail = message.strip_prefix('\u{1}');
            (*number, if detail.is_some() { 2 } else { 1 }, 11, detail.unwrap_or(message).to_owned())
        }
        CasError::Sql { number: number @ (5004 | 5011), message } if message.starts_with('\u{1}') => {
            (*number, 5, if *number == 5004 { 16 } else { 14 }, message[1..].to_owned())
        }
        // SEC: erros de seguranca (229/230/262/916/15xxx...) com estado/severidade do SQL Server.
        CasError::Sql { number, message } if cassql_auth::sec_error_class(*number).is_some() => {
            let (st, sv) = cassql_auth::sec_error_class(*number).unwrap_or((1, 16));
            (*number, st, sv, message.clone())
        }
        CasError::Sql { number, message } => {
            let state = match *number {
                515 => 2,
                8197 => 4,
                443 => function_effect_state(message),
                153 if message.contains("flush_interval_seconds") => 5,
                153 if message.contains("interval_length_minutes") => 6,
                12401 if message.starts_with("The QUERY_STORE option") => 2,
                12452 if message.contains("total_execution_cpu_time_ms") => 2,
                226 => 6,
                5011 => 9,
                5004 => 6,
                214 | 313 => 51,
                12405 => 4,
                12421 => 2,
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
                153 if message.contains("interval_length_minutes") => 16,
                22004 if message.ends_with("Invalid Parameter") => 15,
                22004 if message.contains("nvalid ") => 12,
                102 | 103 | 105 | 111 | 113 | 128 | 134 | 153 | 156 | 170 | 174 | 178 | 191 | 195 | 319 | 10705 | 12401 | 12452 | 10759 | 11719 | 4103 | 1074 | 1046 | 2110 => 15, // PAR: +113, +191
                18456 | 6102 | 2557 | 2571 | 5011 | 12421 => 14,
                12406 => 11,
                8631 => 17, // PAR
                596 => 21,
                18059 => 20,
                1222 => 16,
                _ => 16,
            };
            (*number, state, sev, message.clone())
        }
        CasError::Permission(msg) => (229, 5, 14, msg.clone()),
        CasError::ProcedureParameterConversion(msg) => (8114, 5, 16, msg.clone()),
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
        CasError::RaftV4TooLarge => (40510, 1, 16, err.to_string()),
        CasError::RaftV4PolicyChanged => (40512, 1, 16, err.to_string()),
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

/// KILL ou `ROLLBACK IMMEDIATE` atingiu a sessão durante o lote: nada mais dela executa nem confirma.
pub(crate) fn ensure_not_killed(engine: &Engine, session: &SessionState) -> CasResult<()> {
    change_set::check_leader()?;
    // No Raft o registro de sessões é local e não pode influenciar a aplicação do log.
    if engine.diag.is_killed(session.session_id as i32) && !cassql_core::det::is_active() {
        return Err(CasError::Sql {
            number: 596,
            message: "Cannot continue the execution because the session is in the kill state.".into(),
        });
    }
    if cassql_core::det::is_local_query() { cassql_core::det::check_local_query()?; }
    clr::check_deadline(session.clr_deadline)
}

/// O cliente cancelou o lote: nada mais dele roda, nem o CATCH. No Raft não vale, como o KILL.
pub(crate) fn ensure_not_canceled(session: &SessionState) -> CasResult<()> {
    if !cassql_core::det::is_active() && cassql_types::cancel::requested(session.session_id) {
        return Err(CasError::Sql { number: 3617, message: "The batch was canceled by the client.".into() });
    }
    Ok(())
}

/// `ensure_not_killed` e o cancelamento do cliente, para as esperas por trava.
pub(crate) fn ensure_not_interrupted(engine: &Engine, session: &SessionState) -> CasResult<()> {
    ensure_not_killed(engine, session)?;
    ensure_not_canceled(session)
}

fn ensure_not_interrupted_id(engine: &Engine, id: u16) -> CasResult<()> {
    if engine.diag.is_killed(i32::from(id)) {
        return Err(CasError::Sql { number: 596, message: "Cannot continue the execution because the session is in the kill state.".into() });
    }
    if cassql_types::cancel::requested(id) {
        return Err(CasError::Sql { number: 3617, message: "The batch was canceled by the client.".into() });
    }
    Ok(())
}

/// Laço par a par: confere o KILL e o cancelamento do cliente a cada 1.024 pares, contados no total, e não por linha.
/// A consulta do cancelamento pega uma trava do processo inteiro. No Raft não vale: a aplicação do log tem de ser igual em todos os nós.
pub(crate) fn check_pairs(engine: &Engine, session: &SessionState, seen: &std::cell::Cell<usize>) -> CasResult<()> {
    seen.set(seen.get() + 1);
    if !seen.get().is_multiple_of(1024) || cassql_core::det::is_active() {
        return Ok(());
    }
    ensure_not_interrupted(engine, session)
}

/// RT: erros de statement que NAO abortam o lote (SQL Server: statement-terminating).
pub(crate) fn statement_error_continues(session: &SessionState, err: &CasError) -> bool {
    // RT2: RAISERROR (numero >= 50000 sem THROW) nao honra XACT_ABORT: o lote continua.
    let raiserror = !session.batch_abort && matches!(err, CasError::Sql { number, .. } if *number >= 50000);
    if session.try_depth > 0
        || session.strict_depth > 0
        || (session.xact_abort && !raiserror)
        || session.batch_abort
        || aborts_batch(err)
        || change_set::ends_batch(err)
    {
        return false;
    }
    match err {
        CasError::Sql { number, .. } => !matches!(
            *number,
            102 | 105 | 134 | 137 | 156 | 170 | 207 | 208 | 217 | 257 | 596 | 3609 | 3617 | 1205
        ),
        CasError::NotFound(_) | CasError::Invalid(_) => false,
        CasError::ProcedureParameterConversion(_) => true,
        CasError::Permission(_) => true,
        _ => false,
    }
}

fn aborts_batch(err: &CasError) -> bool {
    !cassql_core::det::is_active() && matches!(err, CasError::Sql { number: 241 | 245 | 295 | 650 | 3623 | 3906 | 8114 | 8169 | 9420, .. })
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
    let clr_type_missing = ee.number == 6556;
    session.last_error = ee.number;
    // SQL Server acrescenta 3621 aos erros de execucao de INSERT/UPDATE/DELETE/MERGE (nao a SELECT/RAISERROR/THROW).
    let terminated = dml && ee.number != 3621 && !(50000..60000).contains(&ee.number)
        || matches!(ee.number, 515 | 547 | 2601 | 2627 | 2628 | 544 | 8101 | 3906);
    out.events.push(ExecEvent::Error(ee));
    if clr_type_missing {
        out.events.push(ExecEvent::Error(ExecError {
            number: 6597,
            state: 1,
            severity: 16,
            message: "Falha na criação do tipo ou agregado CLR.".into(),
            procedure: String::new(),
            line: err_line,
        }));
    }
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
    scan_with_isolation(engine, session, storage_key, session.isolation_level)
}

/// Leitura em réplica do cluster; consulta de função CLR não conta.
pub(crate) fn replica_read(session: &SessionState) -> bool {
    cassql_core::det::current().is_some() && session.clr_context_depth == 0
}

fn scan_with_isolation(engine: &Engine, session: &SessionState, storage_key: &str, isolation: IsolationLevel) -> CasResult<Vec<Vec<u8>>> {
    scan_checked(engine, session, storage_key, isolation, &|_| Ok(()))
}

fn scan_with_index_access(engine: &Engine, session: &SessionState, storage_key: &str, check: impl Fn(&TableMeta) -> CasResult<()>) -> CasResult<Vec<Vec<u8>>> {
    scan_checked(engine, session, storage_key, session.isolation_level, &check)
}

fn scan_checked(engine: &Engine, session: &SessionState, storage_key: &str, isolation: IsolationLevel,
    check: &impl Fn(&TableMeta) -> CasResult<()>,
) -> CasResult<Vec<Vec<u8>>> {
    if cassql_core::det::is_local_query() { return scan_raft_committed(engine, session, storage_key, check); }
    let cat = engine.catalog.lock().unwrap();
    if !cat.storage_ref().has_table(storage_key) {
        return Err(missing_table(&cat, storage_key));
    }
    if let Some(table) = cat.find_table_by_storage_key(storage_key) { check(table)?; }
    let rows = cat.storage_ref().scan_rows_with_ids(storage_key)?;
    // No líder do cluster, a alteração alheia ainda não foi ao log e pode nunca existir.
    if isolation == IsolationLevel::ReadUncommitted && !replica_read(session) && (session.sees_pending || change_set::leader().is_none()) {
        drop(cat);
        return Ok(rows.into_iter().map(|(_, r)| r).collect());
    }
    let others = engine.txn.lock().unwrap().other_active_undo(session.current_txn);
    drop(cat);
    if others.is_empty() {
        return Ok(rows.into_iter().map(|(_, r)| r).collect());
    }
    if others.iter().any(|e| matches!(e, UndoEntry::DropTable { schema, .. } if schema == storage_key)) {
        // Um ALTER TABLE ainda aberto regravou a tabela aqui, com o que a transação dele já tinha mudado: espera o fim dela.
        let tid = begin_session_txn(engine, session, false)?;
        let owner = ObjectLocks { engine, own: Some(tid) };
        lock_wait(engine, session, tid, LockResource::Table(storage_key.to_string()), LockMode::IntentShared)?;
        drop(owner);
        return scan_checked(engine, session, storage_key, isolation, check);
    }
    Ok(confirmed_rows(rows, &others, storage_key))
}

fn scan_raft_committed(engine: &Engine, session: &SessionState, key: &str, check: &impl Fn(&TableMeta) -> CasResult<()>) -> CasResult<Vec<Vec<u8>>> {
    // Uma página por trava. Se uma gravação intercalar mudar o heap ou a visibilidade, descarte a varredura.
    let undo = || {
        let mut entries = Vec::new();
        engine.txn.lock().unwrap().visit_other_table_undo(session.current_txn, &[key], |_, entry| entries.push(entry.clone()));
        entries.reverse();
        entries
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    let mut optimistic = 0;
    loop {
        ensure_not_interrupted(engine, session)?;
        let (version, pages, before) = {
            let cat = engine.catalog.lock().unwrap();
            let meta = cat.find_table_by_storage_key(key).ok_or_else(|| missing_table(&cat, key))?;
            check(meta)?;
            let storage = cat.storage_ref();
            let before = undo();
            if before.iter().any(|entry| matches!(entry, UndoEntry::DropTable { .. })) {
                drop(cat);
                if Instant::now() >= deadline {
                    return Err(CasError::Sql { number: 1222, message: "ALTER TABLE ainda não confirmado durante a leitura Raft.".into() });
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            let pages = storage.table_pages(key)?;
            if optimistic == 2 {
                let mut rows = Vec::new();
                for page in pages {
                    ensure_not_interrupted(engine, session)?;
                    rows.extend(storage.scan_table_page(key, page)?);
                }
                drop(cat);
                return Ok(confirmed_rows(rows, &before, key));
            }
            (storage.table_version(key), pages, before)
        };
        optimistic += 1;
        let mut rows = Vec::new();
        for page in &pages {
            ensure_not_interrupted(engine, session)?;
            let cat = engine.catalog.lock().unwrap();
            let storage = cat.storage_ref();
            if storage.table_version(key) != version || !storage.has_table(key) { break; }
            rows.extend(storage.scan_table_page(key, *page)?);
        }
        let cat = engine.catalog.lock().unwrap();
        let storage = cat.storage_ref();
        if storage.has_table(key) && storage.table_version(key) == version && storage.table_pages(key)? == pages
            && undo() == before {
            drop(cat);
            return Ok(confirmed_rows(rows, &before, key));
        }
    }
}

/// Linhas de uma tabela para contagem. No cluster, sem a alteração pendente de outra sessão; fora dele, o heap como está.
pub(crate) fn countable_rows(engine: &Engine, session: &SessionState, cat: &CatalogManager, key: &str) -> CasResult<Vec<Vec<u8>>> {
    if !cassql_core::det::is_local_query() && change_set::leader().is_none() { return cat.storage_ref().scan_rows(key); }
    let rows = cat.storage_ref().scan_rows_with_ids(key)?;
    let mut undo = Vec::new();
    engine.txn.lock().unwrap().visit_other_table_undo(session.current_txn, &[key], |_, entry| undo.push(entry.clone()));
    undo.reverse();
    Ok(confirmed_rows(rows, &undo, key))
}

/// Tira de `rows` o que as transações abertas mudaram na tabela.
fn confirmed_rows(rows: HeapRows, others: &[UndoEntry], storage_key: &str) -> Vec<Vec<u8>> {
    let mut rows: Vec<(RowId, Vec<u8>, bool)> = rows.into_iter().map(|(i, r)| (i, r, true)).collect();
    // PERF: posição de cada linha, para não procurá-la a cada registro.
    let mut place: HashMap<RowId, usize> = rows.iter().enumerate().map(|(at, (rid, ..))| (*rid, at)).collect();
    // Do mais novo para o mais antigo: o ultimo `old_row` aplicado e o estado confirmado.
    for entry in others.iter().rev() {
        match entry {
            UndoEntry::Insert { table, page_id, slot_id } if table == storage_key => {
                if let Some(at) = place.remove(&RowId::new(*page_id, *slot_id)) {
                    rows[at].2 = false;
                }
            }
            UndoEntry::Update { table, page_id, slot_id, old_row } if table == storage_key => {
                if let Some(at) = place.get(&RowId::new(*page_id, *slot_id)) {
                    rows[*at].1 = old_row.clone();
                }
            }
            UndoEntry::Delete { table, page_id, slot_id, old_row } if table == storage_key => {
                place.insert(RowId::new(*page_id, *slot_id), rows.len());
                rows.push((RowId::new(*page_id, *slot_id), old_row.clone(), true));
            }
            _ => {}
        }
    }
    // O Raft usa a mesma ordem física após reconstruir linhas apagadas.
    if cassql_core::det::current().is_some() {
        rows.sort_by_key(|(id, _, _)| (id.page_id, id.slot_id));
    }
    rows.into_iter().filter(|(_, _, k)| *k).map(|(_, r, _)| r).collect()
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

    pub fn push_result_set(&mut self, mut rs: ResultSet) {
        // Linhas antigas podem exceder o tamanho declarado em UTF-16. O cliente TDS precisa receber um tamanho que comporte os dados.
        for (index, column) in rs.columns.iter_mut().enumerate() {
            let limit = match column.sql_type {
                SqlType::NChar { len } | SqlType::NVarChar { max: Some(len) } => len,
                _ => continue,
            };
            let length = rs.rows.iter().filter_map(|row| match row.get(index) {
                Some(SqlValue::String(s)) if s.len() > limit => Some(s.encode_utf16().count()),
                _ => None,
            }).max().unwrap_or(0);
            if length > limit {
                column.sql_type = if length <= 4000 && matches!(column.sql_type, SqlType::NChar { .. }) {
                    SqlType::NChar { len: length }
                } else {
                    SqlType::NVarChar { max: (length <= 4000).then_some(length) }
                };
            }
        }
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

type TempTable = (TableMeta, Vec<Vec<SqlValue>>);

#[derive(Debug, Clone, Default)]
struct TempUndo {
    name: Option<String>,
    tables: BTreeMap<(usize, String), TempBefore>,
}

#[derive(Debug, Clone)]
struct TempBefore {
    table: Option<TempTable>,
    created_in_scope: bool,
}

#[derive(Debug, Clone)]
struct TempOutputUndo {
    key: String,
    object_id: i32,
    len: usize,
    appended: usize,
    transaction_level: Option<usize>,
}

impl TempOutputUndo {
    fn remove_rows(&self, rows: &mut Vec<Vec<SqlValue>>) {
        let end = self.len.saturating_add(self.appended).min(rows.len());
        if self.len < end { rows.drain(self.len..end); }
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct TempSessionState {
    undo: Vec<TempUndo>,
    output_undo: Vec<Option<TempOutputUndo>>,
    output_depth: usize,
    autocommit_txn: Option<TxnId>,
    scopes: Vec<HashMap<String, Option<TempTable>>>,
    /// Escopo da função em execução; 0 = fora de função.
    function_scope: usize,
    next_id: i32,
}

/// Per-connection / per-session execution state enabling concurrent multi-session TDS execution.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub raft_identity_resets: RaftIdentityResets,
    #[doc(hidden)]
    pub raft_reset_savepoints: Vec<(String, RaftIdentityResets)>,
    #[doc(hidden)]
    pub query_store_observation: Option<query_store::Observation>,
    pub session_id: u16,
    /// Identidade SQL autenticada no LOGIN7 de uma conexão Raft.
    pub cluster_principal_id: Option<i32>,
    pub current_db: String,
    pub login_name: String,
    pub host_name: String,
    pub app_name: String,
    /// Versão do servidor informada a este cliente: a mesma no LOGINACK e em toda consulta da conexão.
    pub server_version: &'static cassql_core::version::ServerVersion,
    pub isolation_level: IsolationLevel,
    /// UPDATE e DELETE procurando as linhas em disputa, que precisam esperar: veem o pendente também no cluster.
    pub sees_pending: bool,
    pub current_txn: Option<TxnId>,
    /// Primeira transação que o pedido atual encerrou por COMMIT (`true`) ou ROLLBACK.
    pub ended_txn: Option<(TxnId, bool)>,
    /// Índice confirmado do BEGIN Raft, usado como descritor da conexão TDS.
    pub cluster_txn_index: Option<u64>,
    /// `ApplicationIntent=ReadOnly` no LOGIN7.
    pub read_intent: bool,
    /// Recusa do grupo de disponibilidade aos bancos de usuário neste nó. O servidor a calcula a cada pedido; o aplicador nunca a tem.
    pub user_databases_refused: Option<(i32, String)>,
    pub trancount: usize,
    pub xact_abort: bool,
    pub nocount: bool,
    pub implicit_transactions: bool,
    pub clr_context_depth: usize,
    pub clr_deadline: Option<Instant>,
    pub identity_insert_table: Option<String>,
    pub variables: HashMap<String, SqlValue>,
    pub session_context: HashMap<String, SqlValue>,
    pub temp_tables: HashMap<String, TempTable>,
    #[doc(hidden)]
    pub temp_state: TempSessionState,
    pub readonly_function_tables: HashSet<String>,
    /// procedures `#p` da sessão (no SQL Server só a sessão que cria as vê; somem no fim da conexão). Antes iam para o catálogo e
    /// outras sessões as viam e executavam (NEO3A r17).
    pub temp_procs: HashMap<String, ProcedureMeta>,
    pub last_rowcount: i64,
    pub last_error: i32,
    pub scope_identity: Option<SqlValue>,
    pub last_identity: Option<SqlValue>,
    pub user_name: String,
    pub collation: Collation,
    /// Bancos UTF-8 no início da instrução; separado da colação usada nas comparações.
    #[doc(hidden)]
    pub utf8_databases: Option<Arc<[String]>>,
    pub catch_error: Option<CatchErrorInfo>,
    pub prepared_stmts: HashMap<i32, PreparedStmt>,
    pub next_prepared_handle: i32,
    pub proc_depth: usize,
    pub function_depth: usize,
    pub broker_identity: Option<broker::ActivationIdentity>,
    pub trigger_depth: usize,
    /// Banco do módulo em execução, dentro do qual vale a cadeia de propriedade; None = lote ou SQL dinâmico.
    pub chain_db: Option<String>,
    /// Banco da tabela cujo DEFAULT está sendo avaliado, quando não é o da sessão: nele se procuram as funções e as sequências.
    pub names_db: Option<String>,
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
    /// W4: SET LOCK_TIMEOUT em ms, como a sessão pediu (-1 = padrão). O prazo que vale é o de `lock_wait_ms`.
    pub lock_timeout: i64,
    pub deadlock_priority: i8,
    /// Cresce a cada efeito que não volta atrás: comando executado (também o de uma função), número de sequência, variável atribuída.
    pub effects: u64,
    /// As permissões como estavam antes de o comando em execução conferir as dele.
    pub permissions_seen: cassql_auth::PermissionVersions,
    pub permission_databases: Arc<Mutex<BTreeSet<String>>>,
    /// Lotes em execução, um dentro do outro (`EXEC ('..')`, `sp_executesql`).
    pub batch_depth: u32,
    /// Resultados, contagens e mensagens que o lote de fora já acumulou, com os das chamadas dele.
    pub results: usize,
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
            raft_identity_resets: Default::default(),
            raft_reset_savepoints: Vec::new(),
            session_id,
            cluster_principal_id: None,
            current_db: "master".to_string(),
            login_name: "sa".to_string(),
            host_name: "localhost".to_string(),
            app_name: "casSQL".to_string(),
            server_version: &cassql_core::version::SQL_SERVER_2025,
            isolation_level: IsolationLevel::ReadCommitted,
            sees_pending: false,
            current_txn: None,
            cluster_txn_index: None,
            ended_txn: None,
            read_intent: false,
            user_databases_refused: None,
            trancount: 0,
            xact_abort: false,
            nocount: false,
            implicit_transactions: false,
            clr_context_depth: 0,
            query_store_observation: None,
            clr_deadline: None,
            identity_insert_table: None,
            variables: HashMap::new(),
            session_context: HashMap::new(),
            temp_tables: HashMap::new(),
            temp_state: TempSessionState::default(),
            readonly_function_tables: HashSet::new(),
            temp_procs: HashMap::new(),
            last_rowcount: 0,
            last_error: 0,
            scope_identity: None,
            last_identity: None,
            user_name: "dbo".to_string(),
            collation: Collation::default(),
            utf8_databases: None,
            catch_error: None,
            prepared_stmts: HashMap::new(),
            next_prepared_handle: 1,
            proc_depth: 0,
            function_depth: 0,
            broker_identity: None,
            trigger_depth: 0,
            chain_db: None,
            names_db: None,
            try_depth: 0,
            strict_depth: 0,
            batch_abort: false,
            date_format: String::new(),
            date_first: 7,
            lock_timeout: -1,
            deadlock_priority: 0,
            effects: 0,
            permissions_seen: Default::default(),
            permission_databases: Default::default(),
            batch_depth: 0,
            results: 0,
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

type RaftIdentityResets = BTreeMap<cassql_core::det::CounterKey, (i64, bool)>;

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
    deadlock_priority: i8,
    row_limit: usize,
    textsize: i32,
    isolation_level: IsolationLevel,
    set_vars: Vec<(String, SqlValue)>,
}

impl SessionState {
    fn temp_owner(&self, key: &str) -> usize {
        self.temp_state.scopes.iter().rposition(|scope| scope.contains_key(key)).map_or(0, |index| index + 1)
    }

    fn temp_id(&mut self) -> i32 {
        self.temp_state.next_id -= 1;
        self.temp_state.next_id
    }

    fn create_temp_table(&mut self, key: String, mut meta: TableMeta, rows: Vec<Vec<SqlValue>>) {
        let mut created_in_scope = false;
        if let Some(scope) = self.temp_state.scopes.last_mut().filter(|_| !key.starts_with("##")) {
            if let std::collections::hash_map::Entry::Vacant(entry) = scope.entry(key.clone()) {
                entry.insert(self.temp_tables.remove(&key));
                created_in_scope = true;
            }
        }
        self.remember_temp_table_before(&key, created_in_scope);
        meta.object_id = self.temp_id();
        self.temp_tables.insert(key, (meta, rows));
    }

    /// Devolve o escopo da função de fora, para `leave_function_temp_scope`.
    fn enter_function_temp_scope(&mut self) -> usize {
        self.temp_state.scopes.push(HashMap::new());
        std::mem::replace(&mut self.temp_state.function_scope, self.temp_state.scopes.len())
    }

    fn leave_function_temp_scope(&mut self, outer: usize) {
        self.leave_temp_scope();
        self.temp_state.function_scope = outer;
    }

    fn leave_temp_scope(&mut self) {
        let owner = self.temp_state.scopes.len();
        for (key, previous) in self.temp_state.scopes.pop().unwrap() {
            if let Some(table) = previous {
                self.temp_tables.insert(key, table);
            } else {
                self.temp_tables.remove(&key);
            }
        }
        for undo in &mut self.temp_state.undo {
            undo.tables.retain(|(scope, _), _| *scope != owner);
        }
    }

    fn remember_temp_table(&mut self, key: &str) {
        self.remember_temp_table_before(key, false);
    }

    fn remember_temp_table_before(&mut self, key: &str, created_in_scope: bool) {
        if !key.starts_with('#') || self.current_txn.is_none() { return; }
        if self.temp_state.undo.is_empty() {
            self.temp_state.undo.push(TempUndo::default());
        }
        let owner = self.temp_owner(key);
        self.temp_state.undo.last_mut().unwrap().tables.entry((owner, key.to_owned()))
            .or_insert_with(|| {
                TempBefore { table: self.temp_tables.get(key).cloned(), created_in_scope }
            });
    }

    fn replace_temp_rows(&mut self, key: &str, rows: Vec<Vec<SqlValue>>) {
        let previous = std::mem::replace(&mut self.temp_tables.get_mut(key).unwrap().1, rows);
        if !key.starts_with('#') || self.current_txn.is_none() { return; }
        if self.temp_state.undo.is_empty() { self.temp_state.undo.push(TempUndo::default()); }
        let owner = self.temp_owner(key);
        self.temp_state.undo.last_mut().unwrap().tables.entry((owner, key.to_owned())).or_insert_with(|| {
            let meta = self.temp_tables[key].0.clone();
            TempBefore { table: Some((meta, previous)), created_in_scope: false }
        });
    }

    fn remember_temp_output(&mut self, key: &str, len: usize, object_id: i32, appended: usize) {
        let tracked = key.starts_with('#') && self.current_txn.is_some() && self.current_txn != self.temp_state.autocommit_txn;
        if tracked { self.remember_temp_table(key); }
        if self.temp_state.output_depth != 0 {
            let transaction_level = tracked.then(|| self.temp_state.undo.len() - 1);
            self.temp_state.output_undo.push(Some(TempOutputUndo { key: key.to_owned(), object_id, len, appended, transaction_level }));
        }
    }

    /// A transação da sessão terminou sem confirmar.
    fn undo_session_txn(&mut self) {
        self.restore_temp_tables(0);
        self.raft_identity_resets.clear();
        self.raft_reset_savepoints.clear();
    }

    fn restore_temp_tables(&mut self, from: usize) {
        for undo in self.temp_state.undo.drain(from..).rev() {
            for ((owner, key), before) in undo.tables.into_iter().rev() {
                let mut previous = before.table;
                if before.created_in_scope {
                    previous = self.temp_state.scopes[owner - 1].remove(&key).flatten();
                }
                if let Some(hidden) = self.temp_state.scopes[owner..].iter_mut().find_map(|scope| scope.get_mut(&key)) {
                    *hidden = previous;
                    continue;
                }
                if let Some(table) = previous {
                    self.temp_tables.insert(key, table);
                } else {
                    self.temp_tables.remove(&key);
                }
            }
        }
        // A restauração já desfez o OUTPUT gravado desde o savepoint.
        for undo in &mut self.temp_state.output_undo {
            if undo.as_ref().is_some_and(|entry| entry.transaction_level.is_some_and(|level| level >= from)) {
                *undo = None;
            }
        }
    }

    fn temp_identity(&mut self, meta: &TableMeta, col: &ColumnMeta, explicit: Option<i64>) -> CasResult<i64> {
        let key = meta.name.to_ascii_lowercase();
        let column = self.temp_tables.get_mut(&key).and_then(|(table, _)| table.columns.iter_mut()
            .find(|column| column.is_identity && column.name.eq_ignore_ascii_case(&col.name)))
            .ok_or_else(|| CasError::Invalid("Coluna IDENTITY temporária não encontrada.".into()))?;
        let next = if let Some(value) = explicit {
            let advances = if column.identity_increment > 0 { value > column.identity_current } else { value < column.identity_current };
            if column.identity_has_generated && !advances {
                return Ok(value);
            }
            value
        } else if column.identity_has_generated {
            column.identity_current.checked_add(column.identity_increment)
                .ok_or_else(|| CasError::Sql { number: 8115, message: "Arithmetic overflow error converting IDENTITY to data type.".into() })?
        } else {
            column.identity_seed
        };
        column.identity_current = next;
        column.identity_has_generated = true;
        if key.starts_with('#') {
            let owner = self.temp_owner(&key);
            let undo_key = (owner, key);
            for undo in &mut self.temp_state.undo {
                if let Some(column) = undo.tables.get_mut(&undo_key).and_then(|before| before.table.as_mut())
                    .filter(|(table, _)| table.object_id == meta.object_id)
                    .and_then(|(table, _)| table.columns.iter_mut().find(|column| column.is_identity && column.name.eq_ignore_ascii_case(&col.name))) {
                    column.identity_current = next;
                    column.identity_has_generated = true;
                }
            }
        }
        Ok(next)
    }

    fn with_temp_output_undo<T>(&mut self, f: impl FnOnce(&mut Self) -> CasResult<T>) -> CasResult<T> {
        let mark = self.temp_state.output_undo.len();
        self.temp_state.output_depth += 1;
        let result = f(self);
        self.temp_state.output_depth -= 1;
        if result.is_err() {
            for undo in self.temp_state.output_undo.drain(mark..).rev().flatten() {
                let visible = self.temp_tables.get_mut(&undo.key).filter(|(meta, _)| meta.object_id == undo.object_id);
                let table = visible.or_else(|| self.temp_state.scopes.iter_mut().rev().find_map(|scope|
                    scope.get_mut(&undo.key).and_then(Option::as_mut).filter(|(meta, _)| meta.object_id == undo.object_id)));
                if let Some((_, rows)) = table {
                    undo.remove_rows(rows);
                }
            }
        } else if self.temp_state.output_depth == 0 {
            self.temp_state.output_undo.clear();
        }
        result
    }

    /// Prazo da espera por trava, em ms. Na aplicação do log do Raft nada espera.
    fn lock_wait_ms(&self) -> u64 {
        cassql_core::det::lock_timeout_ms(u64::try_from(self.lock_timeout).unwrap_or(u64::MAX))
    }

    pub(crate) fn set_scope_save(&self) -> SetScope {
        SetScope {
            nocount: self.nocount,
            xact_abort: self.xact_abort,
            implicit_transactions: self.implicit_transactions,
            date_format: self.date_format.clone(),
            date_first: self.date_first,
            lock_timeout: self.lock_timeout,
            deadlock_priority: self.deadlock_priority,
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
        if failed && self.xact_abort && !s.xact_abort {
            if self.try_depth == 0 {
                self.batch_abort = true;
                if let Some(tid) = self.current_txn.take() {
                    let _ = rollback_full_txn(engine, tid);
                    self.undo_session_txn();
                    self.trancount = 0;
                }
            } else if !cassql_core::det::is_active() {
                if let Some(tid) = self.current_txn {
                    let _ = engine.txn.lock().unwrap().mark_uncommittable(tid);
                }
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
        if self.deadlock_priority != s.deadlock_priority {
            let _ = self.set_deadlock_priority(engine, s.deadlock_priority);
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

    fn set_deadlock_priority(&mut self, engine: &Engine, priority: i8) -> CasResult<()> {
        if let Some(tid) = self.current_txn {
            engine.txn.lock().unwrap().set_deadlock_priority(tid, priority)?;
        }
        self.deadlock_priority = priority;
        let mut priorities = engine.session_priorities.lock().unwrap();
        if priority == 0 {
            priorities.remove(&self.session_id);
        } else {
            priorities.insert(self.session_id, priority);
        }
        Ok(())
    }
}

pub type HaStatusSource = Arc<dyn Fn() -> Option<cassql_catalog::system_views::HaStatus> + Send + Sync>;

/// Shared, thread-safe casSQL database engine coordinating catalog, storage, WAL recovery,
/// ACID transactions/locking, auth, admin, SQL Agent, and live diagnostics.
pub struct Engine {
    ha_status_source: OnceLock<HaStatusSource>,
    ledger: Mutex<ledger::LedgerState>,
    query_store: query_store::QueryStore,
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
    session_priorities: Mutex<HashMap<u16, i8>>,
    // PERF: conjuntos de chaves PK/UNIQUE/FK e expressoes parseadas (ver KeySet / parse_scalar_cached).
    pub(crate) perf_keys: Mutex<HashMap<String, KeySet>>,
    pub(crate) perf_exprs: Mutex<HashMap<String, Arc<Expr>>>,
    clr: clr::ClrRuntime,
    broker_runtime: Mutex<broker::Runtime>,
    broker_wake: tokio::sync::watch::Sender<u64>,
}

/// Faixa dos spids de sessão de usuário (51 é a sessão padrão do motor; acima de 32767 o `@@SPID` smallint saía negativo).
const SPID_FIRST: u16 = 52;
const SPID_LAST: u16 = 32767;

impl Engine {
    pub fn attach_ha_status(&self, source: &HaStatusSource) {
        self.ha_status_source.get_or_init(|| source.clone());
    }

    fn ha_status_source(&self) -> Option<&HaStatusSource> {
        // Entradas antigas também passam pelo executor. Nunca dependem do estado local.
        self.ha_status_source.get().filter(|_| !cassql_core::det::is_active())
    }

    pub fn configure_clr(&mut self, config: Option<cassql_core::config::ClrConfig>, logs: PathBuf) {
        self.clr = clr::ClrRuntime::configured(config, logs);
    }

    pub fn shutdown_clr(&self) {
        self.clr.shutdown();
    }

    /// Marca antes de gravar objeto, permissão ou confiança de formato novo.
    pub fn ensure_new_format(&self) -> CasResult<()> {
        self.catalog.lock().unwrap().storage().ensure_new_format()
    }

    /// Mantém a trava do catálogo entre a marca durável e a publicação do recurso.
    pub fn with_new_format<T>(&self, change: impl FnOnce(&mut CatalogManager) -> CasResult<T>) -> CasResult<T> {
        let mut catalog = self.catalog.lock().unwrap();
        catalog.storage().ensure_new_format()?;
        change(&mut catalog)
    }

    pub fn has_new_features(&self, database: Option<&str>) -> bool {
        self.catalog.lock().unwrap().has_new_features(database)
    }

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
        let engine = Self::open_engine(data_dir, buffer_pool_pages, true, true)?;
        if let Err(error) = ledger::clean_snapshots(&engine.data_dir) {
            tracing::warn!(%error, "Falha ao listar a pasta de dados na limpeza Ledger");
        }
        if let Err(error) = attach::discard_unfinished_imports(&engine) {
            tracing::error!(%error, "Falha ao remover um banco importado pela metade; a proxima abertura tenta de novo");
        }
        Ok(engine)
    }

    /// Abertura Raft com recuperação local, sem a limpeza de snapshots Ledger do modo normal.
    pub fn open_with_raft_recovery(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        Self::open_engine(data_dir, buffer_pool_pages, true, false)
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
        Self::open_engine(data_dir, buffer_pool_pages, false, false)
    }

    fn open_engine(data_dir: PathBuf, buffer_pool_pages: usize, recover_wal: bool, reuse_pages: bool) -> CasResult<Self> {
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
            let mut cat = catalog.lock().unwrap();
            // ponytail: ordem de locks catalogo -> wal (nenhum caminho segura o wal e pede o catalogo). `flush()` so
            // paga fsync se houver bytes novos; no commit o log ja foi sincronizado, entao e barato.
            set_wal_hook(cat.storage(), &wal);
            cat.storage().set_page_reuse(reuse_pages);
        }

        let txn = TxnManager::new();
        let ledger = ledger::LedgerState::open(&catalog.lock().unwrap(), &txn)?;
        let query_store = query_store::QueryStore::open(&data_dir, &catalog.lock().unwrap(), reuse_pages);
        let auth = if reuse_pages { AuthManager::open(&data_dir)? } else { AuthManager::open_for_raft(&data_dir)? };
        for (database, _) in auth.encrypted_databases() {
            tracing::warn!(%database, "SECURITY WARNING: uma versão anterior marcou o banco como criptografado (TDE), mas os dados nunca foram cifrados em disco. \
                Use ALTER DATABASE ... SET ENCRYPTION OFF para limpar a marca.");
        }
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
            ha_status_source: OnceLock::new(),
            clr: clr::ClrRuntime::new(data_dir.join("logs")),
            ledger: Mutex::new(ledger),
            query_store,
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
            session_priorities: Mutex::new(HashMap::new()),
            perf_keys: Mutex::new(HashMap::new()),
            perf_exprs: Mutex::new(HashMap::new()),
            broker_runtime: Mutex::new(broker::Runtime::default()),
            broker_wake: tokio::sync::watch::channel(0).0,
        })
    }

    /// Qualquer falha de leitura ou gravação interrompe a abertura antes de cortar o WAL, e o fechamento não grava mais nada: a
    /// próxima abertura recomeça dele. Só página ilegível não a impede.
    fn recover_local_wal(catalog: &Mutex<CatalogManager>, wal: &mut WalManager) -> CasResult<()> {
        Self::replay_local_wal(catalog, wal).inspect_err(|_| catalog.lock().unwrap().storage().require_recovery())
    }

    fn replay_local_wal(catalog: &Mutex<CatalogManager>, wal: &mut WalManager) -> CasResult<()> {
        let cut = wal.repair_tail()?;
        if cut > 0 {
            tracing::warn!(bytes = cut, "Fim incompleto do caswal.log descartado");
        }
        // Até a 0.2.1 a tabela recriada herdava a chave da apagada: o que foi gravado antes do DROP não é dela.
        let records = wal.read_all()?;
        if records.iter().any(|rec| matches!(&rec.rtype, WalRecordType::CreateTable { table } | WalRecordType::DropTable { table }
            if table.starts_with(WAL_DDL_SNAP_PREFIX) && decode_wal_ddl_payload(table).is_none()))
        {
            return Err(CasError::Storage("O caswal.log tem um registro de CREATE ou DROP TABLE em formato desconhecido. Nada foi alterado.".into()));
        }
        let plan = RecoveryEngine::analyze_and_plan(&records);
        // Na parada limpa o último registro é o Checkpoint, e nenhuma transação ficou aberta.
        let crashed = !plan.uncommitted_txns.is_empty() || records.last().is_some_and(|rec| rec.rtype != WalRecordType::Checkpoint);
        let cited = wal_page_references(&records)?.last().map_or(0, |pid| pid.saturating_add(1));
        catalog.lock().unwrap().storage().reserve_pages(cited)?;
        let rec_idx = std::cell::RefCell::new(RecIdx::new(&records, plan.unlogged_rollbacks));
        let dropped: HashMap<String, u64> = plan.redo_records.into_iter()
            .filter_map(|rec| match rec.rtype {
                WalRecordType::DropTable { table } => Some((decode_wal_ddl_payload(&table).map_or(table, |p| p.storage_key), rec.lsn)),
                _ => None,
            })
            .collect();
        let report = RecoveryEngine::recover_from_wal(
            wal,
            |rec| match &rec.rtype {
                WalRecordType::Insert { table, .. } | WalRecordType::Update { table, .. }
                | WalRecordType::Relocate { table, .. } | WalRecordType::Delete { table, .. }
                    if dropped.get(table).is_some_and(|lsn| rec.lsn < *lsn) => Ok(()),
                _ => apply_wal_redo(&mut catalog.lock().unwrap(), rec, &mut rec_idx.borrow_mut()),
            },
            |rec| apply_wal_undo(&mut catalog.lock().unwrap(), rec, &mut rec_idx.borrow_mut()),
        )?;
        // O WAL já aplicado é descartado depois de persistir o checkpoint.
        {
            let mut cat = catalog.lock().unwrap();
            let unreadable = if crashed { cat.storage_ref().unreadable_pages()? } else { BTreeSet::new() };
            rec_idx.into_inner().finish(&mut cat, wal, &records, unreadable)?;
            // ALTER TABLE confirmado cuja queda veio antes de apagar o armazenamento antigo.
            for rec in records.iter().filter(|rec| report.committed_txns.contains(&rec.txn_id)) {
                let WalRecordType::DropTable { table } = &rec.rtype else { continue };
                let Some(p) = decode_wal_ddl_payload(table) else { continue };
                if cat.storage_ref().has_table(&p.storage_key) && cat.find_table_by_storage_key(&p.storage_key).is_none() {
                    cat.storage().drop_table(&p.storage_key)?;
                }
            }
            reconcile_indexes(&mut cat)?;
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
        // As permissões que transações interrompidas mudaram, da mudança mais nova para a mais antiga, antes de descartar o WAL.
        let images: Vec<String> = plan.undo_records.iter().filter_map(|rec| match &rec.rtype {
            WalRecordType::DropTable { table } => {
                let payload = decode_wal_ddl_payload(table)?;
                payload.security.or(payload.perms)
            }
            _ => None,
        }).collect();
        if !images.is_empty() {
            let data_dir = catalog.lock().unwrap().data_dir().clone();
            let auth = AuthManager::open(data_dir)?;
            images.iter().try_for_each(|image| auth.restore_permissions(image))?;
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
        self.close_session_with(session, || {});
    }

    fn close_session_with(&self, session: &mut SessionState, after_rollback: impl FnOnce()) {
        if let Some(tid) = session.current_txn.take() {
            let _ = rollback_full_txn(self, tid);
            session.undo_session_txn();
            session.trancount = 0;
        }
        self.clear_session_resources(session.session_id);
        self.diag.unregister_session(session.session_id as i32);
        after_rollback();
        // por último: o spid só volta a ser entregue depois de todo o estado dele ter sido limpo
        self.live_spids.lock().unwrap_or_else(|e| e.into_inner()).remove(&session.session_id);
    }

    pub fn clear_session_resources(&self, spid: u16) {
        self.txn.lock().unwrap().lock_manager().release_all(procedural::session_applock_owner(spid));
        self.auth.end_session(spid);
        sec::end_session(spid);
        procedural::drop_session_cursors(spid);
        cassql_types::cancel::clear(spid);
        self.session_priorities.lock().unwrap().remove(&spid);
    }

    /// Restaura o estado do logon antes de devolver uma conexão ao próximo usuário do pool.
    pub fn reset_session(&self, session: &mut SessionState, skip_tran: bool, database: &str) -> CasResult<()> {
        if self.auth.has_exec_context(session.session_id) {
            return Err(CasError::Sql {
                number: 18059,
                message: "The connection has been dropped because the principal that opened it subsequently assumed a new security context, and then tried to reset the connection under its impersonated security context.".into(),
            });
        }
        if !skip_tran && session.current_txn.is_some() {
            self.execute_in_session_strict(session, "ROLLBACK TRANSACTION")?;
        }

        let mut reset = SessionState::new(session.session_id);
        reset.login_name = std::mem::take(&mut session.login_name);
        reset.host_name = std::mem::take(&mut session.host_name);
        reset.app_name = std::mem::take(&mut session.app_name);
        reset.server_version = session.server_version;
        reset.auth_scheme = std::mem::take(&mut session.auth_scheme);
        reset.auth_disabled = session.auth_disabled;
        reset.cluster_principal_id = session.cluster_principal_id;
        reset.isolation_level = session.isolation_level;
        reset.next_prepared_handle = session.next_prepared_handle;
        reset.current_txn = session.current_txn;
        reset.trancount = session.trancount;

        self.clear_session_resources(session.session_id);
        *session = reset;
        if let Some(tid) = session.current_txn {
            let txn = self.txn.lock().unwrap();
            txn.set_xact_abort(tid, false)?;
            txn.set_deadlock_priority(tid, 0)?;
        }
        if database.eq_ignore_ascii_case("master") {
            self.diag.update_session_database(session.session_id as i32, "master");
        } else {
            let sql = format!("USE [{}]", database.replace(']', "]]"));
            self.execute_in_session_strict(session, &sql)?;
        }
        Ok(())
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

    /// A transação está condenada (`XACT_STATE()` -1) e ainda não foi desfeita: só pode ler.
    fn is_doomed(&self, session: &SessionState) -> bool {
        session.current_txn.is_some_and(|tid| self.txn.lock().unwrap().xact_state(tid) == XactState::Uncommittable)
    }

    /// Fim de um lote. A transação condenada não passa do de fora: é desfeita, com 3998 se o próprio erro não encerrou o lote.
    fn end_batch(&self, session: &mut SessionState, result: CasResult<ExecResult>) -> CasResult<ExecResult> {
        session.batch_depth -= 1;
        if session.batch_depth > 0 || !self.is_doomed(session) {
            return result;
        }
        session.trancount = 0;
        if let Some(tid) = session.current_txn.take() {
            let result = rollback_full_txn(self, tid);
            session.undo_session_txn();
            result?;
        }
        let out = match result {
            Ok(out) => out,
            Err(e) if !statement_error_continues(session, &e) => return Err(e),
            Err(e) => finalize_error(session, &e),
        };
        session.partial_out = Some(out);
        Err(CasError::Sql {
            number: 3998,
            message: "Uncommittable transaction is detected at the end of the batch. The transaction is rolled back.".into(),
        })
    }

    /// Erro que encerrou o lote ou o RPC com XACT_ABORT ON: a transação é desfeita. O RAISERROR não conta; o THROW, sim (`batch_abort`).
    fn abort_txn_on_error(&self, session: &mut SessionState, err: &CasError) -> CasResult<()> {
        let raiserror = !session.batch_abort && matches!(err, CasError::Sql { number, .. } if *number >= 50000);
        if !cassql_core::det::is_active() && session.try_depth > 0 && (aborts_batch(err) || session.xact_abort) {
            if let Some(tid) = session.current_txn {
                let _ = self.txn.lock().unwrap().mark_uncommittable(tid);
            }
        } else if aborts_batch(err) || session.xact_abort && !raiserror {
            if let Some(tid) = session.current_txn {
                rollback_full_txn(self, tid)?;
                session.current_txn = None;
                session.undo_session_txn();
                session.trancount = 0;
            }
        }
        Ok(())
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
        let monitored_sql = if session.clr_context_depth != 0 { "[SQL CLR]" } else { clr::diagnostic_sql(sql) };
        let cmd = monitored_sql
            .split_whitespace()
            .next()
            .unwrap_or("BATCH")
            .to_ascii_uppercase();
        self.diag.register_request(RequestInfo {
            session_id: session.session_id as i32,
            request_id: req_id,
            command: cmd,
            sql_text: monitored_sql.to_string(),
            status: "running".to_string(),
            start_time: Utc::now(),
            wait_type: None,
            blocking_session_id: None,
            database_name: session.current_db.clone(),
        });

        if session.batch_depth == 0 {
            session.ended_txn = None;
            session.results = 0;
        }
        session.batch_depth += 1;
        let exec_res = self.execute_batches_inner(session, sql);
        let exec_res = self.end_batch(session, exec_res);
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
                self.diag.record_query_stat(monitored_sql, elapsed_us, row_cnt, true);
                Ok(out)
            }
            Err(err) => {
                let err_num = classify_error(&err).0;
                session.last_error = err_num;
                self.abort_txn_on_error(session, &err)?;
                self.diag.record_query_stat(monitored_sql, elapsed_us, 0, false);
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
        self.execute_typed_rpc(session, proc_name, params, &[])
    }

    pub fn execute_typed_rpc(&self, session: &mut SessionState, proc_name: &str,
        params: &[(Option<String>, SqlValue, bool)], types: &[SqlType]) -> CasResult<ExecResult> {
        self.wal.lock().unwrap().ensure_ready()?;
        let started = Instant::now();
        session.partial_out = None;
        session.batch_abort = false;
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

        if session.batch_depth == 0 {
            session.ended_txn = None;
            session.results = 0;
        }
        session.batch_depth += 1;
        let res = procedural::execute_typed_procedure_call(self, session, proc_name, params, types);
        let res = self.end_batch(session, res);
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
                self.abort_txn_on_error(session, &e)?;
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
    /// Permissões antes da mudança, num registro só delas. A 0.2.0 ignora o campo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    perms: Option<String>,
    /// A imagem real; `snap` continua presente para a leitura de transações encerradas pela 0.2.3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    security: Option<String>,
}

/// Guarda as permissões do securável antes de uma mudança: o ROLLBACK e a recuperação as devolvem.
fn log_permissions(engine: &Engine, tid: Option<TxnId>, db: &str, class: PermClass, object: &str) -> CasResult<()> {
    let Some(tid) = tid.filter(|_| !cassql_core::det::is_active() || cassql_core::det::is_raft_sql_v3()) else { return Ok(()) };
    let image = engine.auth.permission_image(db, class, object)?;
    log_security_image(engine, tid, image, matches!(class, PermClass::Database | PermClass::User | PermClass::Role))
}

fn log_security_image(engine: &Engine, tid: TxnId, image: String, new_format: bool) -> CasResult<()> {
    // A 0.2.3 não tenta interpretar `perms` de uma transação encerrada. Se ela tiver de desfazer este registro,
    // a imagem inválida interrompe a recuperação antes de descartar o WAL.
    let (perms, security) = if new_format {
        ("WAL de segurança requer casSQL 0.2.4".into(), Some(image.clone()))
    } else {
        (image.clone(), None)
    };
    let payload = WalDdlPayload { storage_key: String::new(), snap: Vec::new(), rows: Vec::new(), perms: Some(perms), security };
    {
        let mut wal = engine.wal.lock().unwrap();
        wal.append(tid.0, WalRecordType::DropTable { table: format!("{WAL_DDL_SNAP_PREFIX}{}", serde_json::to_string(&payload)?) })?;
        wal.flush()?;
    }
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Permissions(image))
}

fn drop_permissions(engine: &Engine, tid: Option<TxnId>, db: &str, class: PermClass, object: &str) -> CasResult<()> {
    if !engine.auth.has_permissions(db, class, object) {
        return Ok(());
    }
    log_permissions(engine, tid, db, class, object)?;
    engine.auth.clear_permissions(db, class, object)
}

/// Permissões que sobraram de um objeto apagado não passam para o próximo com o mesmo nome. Os nomes já estão travados, e o que
/// existe não é tocado. Nunca chamar com o catálogo preso.
fn forget_permissions(engine: &Engine, tid: Option<TxnId>, names: &[(String, String, String)]) -> CasResult<()> {
    for (db, schema, name) in names.iter().filter(|(_, _, name)| !name.is_empty()) {
        if engine.catalog.lock().unwrap().get_object_id(db, schema, name).is_none() {
            drop_permissions(engine, tid, db, PermClass::Object, &format!("{schema}.{name}"))?;
        }
    }
    Ok(())
}

/// Antes do `sp_rename`: `names` é o objeto e, se é ele que muda, o nome novo; `column`, a coluna e o nome novo dela. O nome
/// antigo só perde as permissões depois: uma queda no meio não pode deixar o objeto sem o DENY.
pub(crate) fn carry_permissions(engine: &Engine, cat: &CatalogManager, tid: Option<TxnId>, names: &[(String, String, String)], column: Option<(&str, &str)>) -> CasResult<()> {
    let object = |(_, schema, name): &(String, String, String)| format!("{schema}.{name}");
    let taken = |(db, schema, name): &(String, String, String)| cat.get_object_id(db, schema, name).is_some();
    match (names, column) {
        ([old, new], _) if !taken(new) => {
            log_permissions(engine, tid, &new.0, PermClass::Object, &object(new))?;
            engine.auth.copy_object_permissions(&old.0, &object(old), &object(new))
        }
        ([target, ..], Some((old, new))) => {
            let (db, schema, name) = target;
            let columns = cat.get_table_in_db(db, schema, name).map(|t| &t.columns)
                .or_else(|| cat.get_view_in_db(db, schema, name).map(|v| &v.columns));
            let has = |column: &str| columns.is_some_and(|cols| cols.iter().any(|c| c.name.eq_ignore_ascii_case(column)));
            if !has(old) || has(new) {
                return Ok(());
            }
            log_permissions(engine, tid, db, PermClass::Object, &object(target))?;
            engine.auth.change_column_permissions(db, &object(target), old, Some(new))
        }
        _ => Ok(()),
    }
}

/// Quem tem cada nome com permissão: criação do banco, número e criação do objeto. O número sozinho não prova que o objeto é o
/// mesmo: num backup de outro servidor ele pode ser o de outro.
type PermissionOwners = Vec<(PermClass, String, Option<[i64; 3]>)>;

/// Número do securável sem schema. Só o nome do serviço diferencia maiúsculas.
pub(crate) fn securable_id(cat: &CatalogManager, db: &str, class: PermClass, name: &str) -> Option<i32> {
    let database = cat.get_database(db)?;
    match class {
        PermClass::Service => database.broker.as_ref()?.services.iter().find(|s| s.name == name).map(|s| s.id),
        PermClass::Contract => std::iter::once(cassql_catalog::broker_default_contract()).find(|c| c.name.eq_ignore_ascii_case(name)).map(|c| c.id)
            .or_else(|| database.broker.as_ref()?.contracts.iter().find(|c| c.name.eq_ignore_ascii_case(name)).map(|c| c.id)),
        PermClass::MessageType => cassql_catalog::broker_system_message_types().find(|m| m.name.eq_ignore_ascii_case(name)).map(|m| m.id)
            .or_else(|| database.broker.as_ref()?.message_types.iter().find(|m| m.name.eq_ignore_ascii_case(name)).map(|m| m.id)),
        PermClass::Assembly => database.assemblies.iter().find(|a| a.name.eq_ignore_ascii_case(name)).map(|a| a.id),
        PermClass::Type => {
            let (schema, name) = name.split_once('.')?;
            cat.get_user_type_in_db(db, schema, name).map(|ut| ut.object_id)
        }
        _ => None,
    }
}

fn permission_owner(cat: &CatalogManager, db: &str, class: PermClass, name: &str) -> Option<[i64; 3]> {
    let born = cat.get_database(db)?.created_at_ms;
    if class == PermClass::Schema {
        // ponytail: o schema não guarda a data; vale o número dele no banco.
        return cat.get_schema(db, name).map(|s| [born, s.schema_id.into(), 1]);
    }
    if class != PermClass::Type && class.securable_prefix().is_some() {
        let id = securable_id(cat, db, class, name)?;
        // ponytail: o serviço não guarda a data; vale o número dele no banco.
        let created = cat.get_database(db)?.assemblies.iter()
            .find(|a| class == PermClass::Assembly && a.id == id).map_or(1, |a| a.created_at_ms);
        return Some([born, id.into(), created]);
    }
    let (schema, object) = name.split_once('.')?;
    if class == PermClass::Type {
        let ut = cat.get_user_type_in_db(db, schema, object)?;
        return Some([born, ut.object_id.into(), ut.created_at_ms]);
    }
    let id = cat.get_object_id(db, schema, object)?;
    let created = cat.get_table_in_db(db, schema, object).map(|o| o.created_at_ms)
        .or_else(|| cat.get_view_in_db(db, schema, object).map(|o| o.created_at_ms))
        .or_else(|| cat.get_procedure_in_db(db, schema, object).map(|o| o.created_at_ms))
        .or_else(|| cat.get_function_in_db(db, schema, object).map(|o| o.created_at_ms))
        .or_else(|| cat.get_sequence_in_db(db, schema, object).map(|o| o.created_at_ms));
    Some([born, id.into(), created.unwrap_or_default()])
}

fn permission_owners(engine: &Engine, cat: &CatalogManager, db: &str) -> PermissionOwners {
    engine.auth.permission_names(db).into_iter().map(|(class, name)| {
        let owner = permission_owner(cat, db, class, &name);
        (class, name, owner)
    }).collect()
}

/// Depois do RESTORE, com `before` lido antes dele: as permissões seguem o objeto, também se o backup o traz com outro nome. Sem
/// prova de que é o mesmo (data ausente ou diferente), o GRANT sai, com aviso, e o DENY fica.
fn settle_permissions(engine: &Engine, cat: &CatalogManager, db: &str, before: &PermissionOwners, out: &mut ExecResult) -> CasResult<()> {
    let names = engine.auth.permission_names(db);
    let now: Vec<Option<String>> = names.iter().map(|(class, name)| {
        let owner = before.iter().find(|(c, n, _)| c == class && n == name)?.2.filter(|owner| !owner.contains(&0))?;
        let id = i32::try_from(owner[1]).ok()?;
        let place = match class {
            PermClass::Schema => name.clone(),
            PermClass::Service => cat.get_database(db)?.broker.as_ref()?.services.iter().find(|s| s.id == id)?.name.clone(),
            PermClass::Contract if id == cassql_catalog::broker_default_contract().id => name.clone(),
            PermClass::Contract => cat.get_database(db)?.broker.as_ref()?.contracts.iter().find(|c| c.id == id)?.name.to_ascii_lowercase(),
            PermClass::MessageType if cassql_catalog::broker_system_message_types().any(|m| m.id == id) => name.clone(),
            PermClass::MessageType => cat.get_database(db)?.broker.as_ref()?.message_types.iter().find(|m| m.id == id)?.name.to_ascii_lowercase(),
            PermClass::Assembly => cat.get_database(db)?.assemblies.iter().find(|a| a.id == id)?.name.to_ascii_lowercase(),
            PermClass::Type => {
                let ut = cat.list_user_types_in_db(db).into_iter().find(|ut| ut.object_id == id)?;
                format!("{}.{}", ut.schema, ut.name).to_ascii_lowercase()
            }
            _ => {
                let (schema, object) = cat.get_object_name(db, id)?;
                format!("{schema}.{object}").to_ascii_lowercase()
            }
        };
        (permission_owner(cat, db, *class, &place) == Some(owner)).then_some(place)
    }).collect();
    let fates: Vec<_> = names.iter().zip(&now).map(|((class, name), place)| {
        let fate = match place {
            Some(place) => PermissionFate::Belongs(place.clone()),
            None if names.iter().zip(&now).any(|((c, _), place)| c == class && place.as_ref() == Some(name)) => PermissionFate::Discard,
            None if permission_owner(cat, db, *class, name).is_some() => PermissionFate::Doubt,
            None => PermissionFate::Keep,
        };
        (*class, name.clone(), fate)
    }).collect();
    for grant in engine.auth.settle_permissions(db, &fates)? {
        tracing::warn!(database = ?db, ?grant, "O RESTORE trocou o objeto e retirou a permissão dada ao anterior. Confira e refaça, se couber.");
        out.push_info(format!("RESTORE replaced the object and removed this permission. Review it and run it again if needed: {grant}"));
    }
    Ok(())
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
        perms: None,
        security: None,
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
        } => {
            idx.set(catalog, table, RowId::new(*from_page_id, *from_slot_id), None)?;
            idx.set(catalog, table, RowId::new(*to_page_id, *to_slot_id), Some(after))?;
        }
        // CREATE e DROP confirmados já estão no disco: o catálogo é gravado antes do registro Commit. Refazê-los apagaria ou
        // traria de volta uma tabela que mudou depois.
        WalRecordType::Insert { table, data, rid: Some(rid) } => idx.set(catalog, table, RowId::new(rid.0, rid.1), Some(data))?,
        WalRecordType::Insert { table, data, rid: None } => {
            if catalog.storage_ref().has_table(table) && idx.redo_needs_insert(catalog, table, data, rec.lsn)? {
                idx.missing.push((table.clone(), data.clone()));
            }
        }
        WalRecordType::Update { table, page_id, slot_id, after, .. } => {
            let rid = RowId::new(*page_id, *slot_id);
            // Ausente: um ROLLBACK posterior, de versão anterior, a devolveu em outro lugar.
            if readable(idx.current(catalog, table, rid))? != Some(None) {
                idx.set(catalog, table, rid, Some(after))?;
            }
        }
        WalRecordType::Delete { table, page_id, slot_id, .. } => idx.set(catalog, table, RowId::new(*page_id, *slot_id), None)?,
        _ => {}
    }
    Ok(())
}

fn apply_wal_undo(catalog: &mut CatalogManager, rec: &WalRecord, idx: &mut RecIdx) -> CasResult<()> {
    match &rec.rtype {
        // Registro de permissões: `recover_local_wal` o desfaz.
        WalRecordType::DropTable { table } if decode_wal_ddl_payload(table).is_some_and(|p| p.perms.is_some()) => {}
        WalRecordType::Relocate {
            table, from_page_id, from_slot_id, to_page_id, to_slot_id, before, after,
        } => {
            let from = RowId::new(*from_page_id, *from_slot_id);
            if let Some(to) = idx.locate(catalog, rec, table, RowId::new(*to_page_id, *to_slot_id), before, after)? {
                idx.set(catalog, table, to, None)?;
                idx.set(catalog, table, from, Some(before))?;
            }
        }
        WalRecordType::CreateTable { table } => {
            let sk = decode_wal_ddl_payload(table)
                .map(|p| p.storage_key)
                .unwrap_or_else(|| table.clone());
            // `drop_table_in_db` não devolve o erro do armazenamento, que por isso sai antes.
            if catalog.storage_ref().has_table(&sk) {
                catalog.storage().drop_table(&sk)?;
            }
            if let Some(t) = catalog.find_table_by_storage_key(&sk).cloned() {
                catalog.undo_create_table(&t.database, &t.schema, &t.name)?;
            }
            idx.forget(&sk);
        }
        WalRecordType::DropTable { table } => {
            if let Some(payload) = decode_wal_ddl_payload(table) {
                // Uma queda no meio de desfazer o DROP deixa a tabela de volta sem todas as linhas: recomeça do registro.
                // O ALTER TABLE não guarda linhas nele, porque as antigas continuam no lugar.
                if !payload.rows.is_empty() && catalog.storage_ref().has_table(&payload.storage_key) {
                    catalog.storage().drop_table(&payload.storage_key)?;
                }
                // O que sair do catálogo não é apagado aqui: o que a transação criou tem o próprio registro CreateTable.
                let r = catalog.ddl_restore(&payload.snap)?;
                // Os índices ficam para `reconcile_indexes`.
                if let Some(t) = r.table {
                    // O DROP já esvaziou as páginas; o registro guarda suas linhas e impede reuso enquanto estiver no WAL.
                    if !payload.rows.is_empty() {
                        idx.forget(&t.storage_key);
                    }
                    for page_id in payload.rows.iter().map(|(page_id, _, _)| *page_id).collect::<BTreeSet<_>>() {
                        catalog.storage().clear_page(page_id)?;
                    }
                    for (page_id, slot_id, row) in &payload.rows {
                        idx.set(catalog, &t.storage_key, RowId::new(*page_id, *slot_id), Some(row))?;
                    }
                    idx.restored.insert(t.storage_key);
                }
            }
        }
        WalRecordType::Insert { table, data, rid } => {
            // Sem RowId, a ultima linha igual.
            let rid = match rid {
                Some(rid) => Some(RowId::new(rid.0, rid.1)),
                None => idx.copies(catalog, table, data)?.iter().max().copied(),
            };
            if let Some(rid) = rid {
                idx.set(catalog, table, rid, None)?;
            }
        }
        WalRecordType::Update { table, page_id, slot_id, before, after } => {
            if let Some(rid) = idx.locate(catalog, rec, table, RowId::new(*page_id, *slot_id), before, after)? {
                idx.set(catalog, table, rid, Some(before))?;
            }
        }
        WalRecordType::Delete { table, page_id, slot_id, before } => {
            let rid = idx.place(RowId::new(*page_id, *slot_id));
            idx.set(catalog, table, rid, Some(before))?;
        }
        WalRecordType::Clr { table, .. } => {
            for (_, old, new) in serde_json::from_str::<Vec<RowRemap>>(table)? {
                idx.moved.insert(RowId::new(old.0, old.1), RowId::new(new.0, new.1));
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
    let Some(mut sample) = engine.query_store.begin(engine, session, stmt, raw_sql) else {
        return exec_non_procedural_retriable(engine, session, stmt, raw_sql, out);
    };
    let previous = std::mem::replace(&mut session.query_store_observation, sample.observation.take());
    let result = exec_non_procedural_retriable(engine, session, stmt, raw_sql, out);
    let observation = std::mem::replace(&mut session.query_store_observation, previous);
    engine.query_store.finish(sample, observation, &result, session.last_rowcount);
    result
}

fn exec_non_procedural_retriable(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    engine.wal.lock().unwrap().ensure_ready()?;
    // Quem esperou um ALTER TABLE conhecia a definição anterior: o comando, já desfeito, recomeça com a nova.
    let mut rounds = 0;
    let effects = session.effects;
    // `SET @v = ...` muda a variável antes de o comando terminar: ela recomeça com ele.
    let variables = match stmt {
        Statement::Update { assignments, .. } => assignments.iter().any(|a| a.target.name().starts_with('@')),
        stmt => matches!(stmt, Statement::Merge { .. }),
    }
    .then(|| session.variables.clone());
    loop {
        let _binary_text_scope = eval::BinaryTextScope::enter();
        let Err(e) = exec_non_procedural_inner(engine, session, stmt, raw_sql, out) else {
            return Ok(());
        };
        rounds += 1;
        let again = matches!(e, CasError::Sql { number: STALE_TABLE, .. }) && rounds < DML_ROUNDS
            && (matches!(stmt, Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
                | Statement::Merge { .. } | Statement::TruncateTable { .. })
                // A consulta não tem o que desfazer: só recomeça se ainda não causou nada.
                || matches!(stmt, Statement::Query(_)) && session.effects == effects)
            // A procedure já executou: repetir o comando repetiria os efeitos dela.
            && !matches!(stmt, Statement::Insert { source: InsertSource::Exec(_), .. });
        if !again {
            return Err(with_table_names(engine, e));
        }
        if let Some(variables) = &variables {
            session.variables.clone_from(variables);
        }
        session.permissions_seen = engine.auth.permission_versions();
    }
}

/// Chave duplicada e espera por trava citam a chave de armazenamento; o usuário conhece a tabela pelo nome atual.
fn with_table_names(engine: &Engine, error: CasError) -> CasError {
    let CasError::Sql { number: number @ (1205 | 1222 | 2601), message } = error else { return error };
    let cat = engine.catalog.lock().unwrap();
    let dbs = cat.list_databases();
    let table = dbs.iter().flat_map(|d| cat.tables_in_db(&d.name)).filter(|t| message.contains(&t.storage_key))
        .max_by_key(|t| t.storage_key.len());
    let message = match table {
        Some(t) => message.replace(&format!("{}::", t.storage_key), "").replace(&t.storage_key, &format!("{}.{}", t.schema, t.name)),
        None => message,
    };
    CasError::Sql { number, message }
}

/// DDL que só muda o catálogo, já com ele travado, gravado de uma vez no fim. Se `change` falhar, tudo volta como estava.
/// Dentro de transação, a imagem anterior vai ao WAL antes da mudança e ao undo depois dela. O registro é um DropTable
/// sem `storage_key`: a recuperação o desfaz e nenhuma versão tem o que refazer.
pub(crate) fn with_catalog_undo<T>(
    engine: &Engine,
    tid: Option<TxnId>,
    cat: &mut CatalogManager,
    capture: impl FnOnce(&CatalogManager) -> Vec<Vec<u8>>,
    change: impl FnOnce(&mut CatalogManager) -> CasResult<T>,
) -> CasResult<T> {
    let snaps = capture(cat);
    let lsns = if let Some(tid) = tid {
        let mut wal = engine.wal.lock().unwrap();
        let lsns = snaps.iter()
            .map(|snap| wal.append(tid.0, WalRecordType::DropTable { table: encode_wal_ddl_payload(String::new(), snap.clone(), Vec::new()) }))
            .collect::<CasResult<Vec<_>>>()?;
        wal.flush()?;
        lsns
    } else {
        Vec::new()
    };
    cat.hold_persist(true)?;
    let result = change(cat).and_then(|done| cat.hold_persist(false).map(|()| done));
    if result.is_err() {
        // O arquivo do catálogo ainda é o de antes: volta o que mudou na memória e nos índices.
        cat.hold_persist(true)?;
        for snap in snaps.iter().rev() {
            if let Err(error) = cat.ddl_restore(snap).and_then(|restored| restored.table.map_or(Ok(()), |table| sync_indexes(cat, &table))) {
                if cassql_core::det::is_raft_sql_v3() { return Err(deterministic_dml_error(error)); }
                tracing::error!(%error, "Falha ao desfazer um DDL recusado: o catálogo em memória pode estar diferente do gravado");
            }
        }
        if let Err(error) = cat.hold_persist(false) {
            if cassql_core::det::is_raft_sql_v3() { return Err(deterministic_dml_error(error)); }
            tracing::error!(%error, "Falha ao gravar o catálogo depois de desfazer um DDL recusado");
        }
    }
    let Some(tid) = tid else { return result };
    if result.is_ok() {
        engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps, rows: Vec::new() })?;
    } else {
        // Nada mudou: a recuperação não pode devolver a imagem por cima do que outra sessão confirmar depois.
        let mut wal = engine.wal.lock().unwrap();
        for undo_lsn in lsns {
            wal.append(tid.0, WalRecordType::Clr { undo_lsn, table: String::new() })?;
        }
        wal.flush()?;
    }
    result
}

/// Banco criado ou restaurado num nome livre. SEC: versões anteriores deixavam a segurança e as chaves no nome antigo ao
/// renomear um banco; o novo não pode herdá-las. O criador vira dbo.
pub(crate) fn claim_database_name(engine: &Engine, session: &SessionState, name: &str) -> CasResult<()> {
    engine.auth.drop_database_security(name)?;
    sec::move_database_keys(engine, None, name, cassql_auth::SecurityRename::Moved)?;
    let _ = engine.auth.set_database_owner(name, &session.login_name);
    Ok(())
}

/// Travas de um DDL: numa transação valem até o fim dela; fora, até este valor sair de escopo.
pub(crate) struct ObjectLocks<'a> {
    engine: &'a Engine,
    own: Option<TxnId>,
}

impl Drop for ObjectLocks<'_> {
    fn drop(&mut self) {
        if let Some(tid) = self.own {
            if let Ok(txn) = self.engine.txn.lock() {
                let _ = txn.rollback(tid);
            }
            self.engine.txn_spid.lock().unwrap().remove(&tid.0);
        }
    }
}

/// Quem muda o catálogo sem passar pelo COMMIT grava antes o ROLLBACK pendente: sem o Abort, uma queda o desfaria por cima.
pub(crate) fn settle_aborts(engine: &Engine, cat: &mut CatalogManager) -> CasResult<()> {
    if cassql_core::det::is_active() || !engine.wal.lock().unwrap().has_pending_aborts() {
        return Ok(());
    }
    cat.storage().commit_flush()?;
    cat.flush_pending()?;
    engine.wal.lock().unwrap().resolve_aborts()
}

/// Trava os nomes e as tabelas em que um DDL mexe. O ROLLBACK devolve a imagem do nome: sem a trava, apagaria a tabela que outra
/// sessão criasse nele ou o que ela mudasse na tabela. Nunca chamar com o catálogo preso.
pub(crate) fn lock_objects<'a>(
    engine: &'a Engine,
    session: &SessionState,
    names: &[(String, String, String)],
    tables: impl Fn(&CatalogManager) -> Vec<String>,
) -> CasResult<ObjectLocks<'a>> {
    let mut locks = ObjectLocks { engine, own: None };
    // No Raft o DDL não entra em transação, e o que mexe em tabela existente é recusado se houver alguma aberta.
    if names.is_empty() || cassql_core::det::is_active() {
        return Ok(locks);
    }
    let tid = if let Some(tid) = session.current_txn { tid } else {
        let tid = begin_session_txn(engine, session, false)?;
        locks.own = Some(tid);
        tid
    };
    let mut names: Vec<String> = names.iter().map(|(db, schema, name)| format!("{db}.{schema}.{name}").to_lowercase()).collect();
    names.sort();
    names.dedup();
    for name in names {
        lock_wait(engine, session, tid, LockResource::Object(name), LockMode::Exclusive)?;
    }
    loop {
        let keys = tables(&engine.catalog.lock().unwrap());
        let locked = keys.into_iter()
            .try_for_each(|key| lock_wait(engine, session, tid, LockResource::Table(key), LockMode::Exclusive));
        match locked {
            Err(CasError::Sql { number: STALE_TABLE, .. }) => continue,
            locked => {
                locked.map_err(|e| with_table_names(engine, e))?;
                break;
            }
        }
    }
    // Só depois das travas: o ROLLBACK que as soltou pode ter ficado pendente.
    let mut cat = engine.catalog.lock().unwrap();
    engine.wal.lock().unwrap().ensure_ready()?;
    settle_aborts(engine, &mut cat)?;
    Ok(locks)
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

/// RT2: captura imagens para ROLLBACK de DDL. No DROP TABLE guarda tambem as linhas.
/// ponytail: snapshot do catalogo por objeto; indices do storage sao reconciliados no restore; so CREATE/ALTER/DROP TABLE,
/// Linhas copiadas na memória: O(tabela) no DROP.
fn ddl_capture_targets(
    cat: &CatalogManager,
    targets: &[(String, String, String)],
    schemas_db: Option<&str>,
    stmt: &Statement,
) -> CasResult<DdlPre> {
    let mut snaps = Vec::new();
    let mut rows = Vec::new();
    if let Some(db) = schemas_db {
        snaps.push(cat.ddl_capture_schemas(db));
    }
    for (db, schema, name) in targets {
        if !locks_table(stmt) {
            snaps.push(cat.ddl_capture_beside_table(db, schema, name));
            if removes_view_triggers(cat, stmt, db, schema, name) {
                snaps.extend(cat.list_triggers_for_table(db, schema, name).iter()
                    .map(|tr| cat.ddl_capture_beside_table(&tr.database, &tr.schema, &tr.name)));
            }
            continue;
        }
        snaps.push(cat.ddl_capture(db, schema, name));
        if matches!(stmt, Statement::DropTable { .. }) {
            if let Some(t) = cat.get_table_in_db(db, schema, name).filter(|t| t.ledger.is_none()) {
                // Linhas ilegíveis não teriam como voltar: o DROP só é aceito fora de transação.
                let rs = cat.storage_ref().scan_rows_with_ids(&t.storage_key)?;
                rows.push((
                    t.storage_key.clone(),
                    rs.into_iter().map(|(r, b)| (r.page_id, r.slot_id, b)).collect(),
                ));
            }
        }
    }
    Ok((snaps, rows))
}

fn removes_view_triggers(cat: &CatalogManager, stmt: &Statement, db: &str, schema: &str, name: &str) -> bool {
    match stmt {
        Statement::DropView { .. } => cat.get_view_in_db(db, schema, name).is_some(),
        Statement::CreateView { .. } => !cat.object_name_taken(db, schema, name),
        _ => false,
    }
}

/// O DDL mexe na tabela do nome dado, e por isso a trava? Quem cria não espera pela que já existe: o erro 2714 sai na hora.
fn locks_table(stmt: &Statement) -> bool {
    matches!(stmt, Statement::DropTable { .. } | Statement::CreateIndex { .. } | Statement::DropIndex { .. }
        | Statement::AlterIndex { .. } | Statement::EnableDisableTrigger { .. })
}

/// Executa o comando com os objetos do DDL travados. Dentro de transação guarda a imagem anterior do catálogo (e das linhas, no
/// DROP TABLE), lida só depois da trava.
fn exec_with_object_locks(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let cur = session.current_db.clone();
    if matches!(stmt, Statement::Broker(_)) {
        return exec_statement(engine, session, stmt, raw_sql, out);
    }
    let (mut names, schemas) = ddl_targets(&cur, stmt).unwrap_or_default();
    let object_names = names.len();
    if let Some(external) = stmt.external_name() {
        let db = names.first().map_or(cur.as_str(), |(db, _, _)| db);
        names.push(clr::assembly_lock(db, &external.assembly));
    }
    if schemas {
        names.push((cur.clone(), String::new(), String::new())); // a imagem é a lista inteira de schemas do banco
    }

    // Os gatilhos fazem parte da imagem da tabela ou visão.
    let parent = match stmt {
        Statement::CreateTrigger { table, .. } | Statement::AlterTrigger { table, .. } => ddl_target(&cur, table),
        _ => None,
    };
    // Pai tabela: basta a trava da tabela; o nome pode estar preso por um comando recusado de outra sessão.
    let mut lock_names = names.clone();
    if let Statement::CreateSchema { name, .. } = stmt {
        lock_names.push((cur.clone(), name.clone(), String::new()));
    }
    if let Some((db, schema, name)) = &parent {
        if engine.catalog.lock().unwrap().get_table_in_db(db, schema, name).is_none() {
            lock_names.extend(parent.clone());
        }
    }
    let _locks = lock_objects(engine, session, &lock_names, |cat| {
        let mut keys: Vec<String> = names.iter().filter(|_| locks_table(stmt)).chain(&parent)
            .filter_map(|(db, schema, name)| cat.storage_key_for(db, schema, name)).collect();
        if matches!(stmt, Statement::DropTrigger { .. }) {
            keys.extend(names.iter().filter_map(|(db, schema, name)| cat.get_trigger_in_db(db, schema, name))
                .filter_map(|t| cat.storage_key_for(&t.database, &t.table_schema, &t.table_name)));
        }
        keys
    })?;
    {
        let cat = engine.catalog.lock().unwrap();
        for (db, schema, name) in names.iter().chain(&parent) {
            ledger::guard_ddl(engine, session, &cat, (db, schema, name), stmt)?;
            if let Some(table) = cat.get_table_in_db(db, schema, name) {
                if !ledger_guarded_ddl(table, stmt) { table.ensure_user_writable()?; }
            }
        }
        for (db, schema, name) in &names[..object_names] {
            if removes_view_triggers(&cat, stmt, db, schema, name) {
                lock_target_triggers(engine, session.current_txn.or(_locks.own), &cat, db, schema, name)?;
            }
        }
    }
    if matches!(stmt, Statement::DropTable { .. }) {
        if let Some(tid) = session.current_txn.or(_locks.own).filter(|_| !cassql_core::det::is_active()) {
            let deleted_names: BTreeSet<_> = {
                let cat = engine.catalog.lock().unwrap();
                names.iter().filter_map(|(db, schema, table)| cat.get_table_in_db(db, schema, table))
                    .flat_map(|table| table.constraints.iter().map(|c| format!("{}.{}.{}", table.database, table.schema, c.name).to_lowercase()))
                    .collect()
            };
            for name in deleted_names {
                lock_wait(engine, session, tid, LockResource::Object(name), LockMode::Exclusive)?;
            }
        }
    }
    // Permissão retirada durante a espera: recusa antes de qualquer efeito.
    if !names.is_empty() && sec::permissions_outdated(engine, session) {
        sec::check_stmt(engine, session, stmt)?;
    }
    if let Some(tid) = session.current_txn.filter(|_| stmt.external_name().is_none()
        && !matches!(stmt, Statement::AlterIndex { .. } | Statement::CreateIndex { drop_existing: true, .. })) {
        record_ddl_undo(engine, &cur, stmt, tid)?;
    }
    forget_permissions(engine, session.current_txn, &names[..object_names])?;
    if let Statement::CreateSchema { name, .. } = stmt {
        let exists = engine.catalog.lock().unwrap().schema_exists(&cur, name);
        if !exists {
            drop_permissions(engine, session.current_txn, &cur, PermClass::Schema, name)?;
        }
    }
    exec_statement(engine, session, stmt, raw_sql, out)
}

/// Antes do comando, que pode falhar no meio (`DROP TABLE a, b`). Com o undo registrado, ninguém renomeia nem apaga o banco.
fn record_ddl_undo(engine: &Engine, cur: &str, stmt: &Statement, tid: TxnId) -> CasResult<()> {
    let Some((targets, schemas)) = ddl_targets(cur, stmt) else { return Ok(()) };
    let cat = engine.catalog.lock().unwrap();
    let (snaps, rows) = ddl_capture_targets(&cat, &targets, schemas.then_some(cur), stmt)?;
    // Só objetos da sessão (`#t`): ela mesma os devolve, e o catálogo não mudou.
    if snaps.is_empty() && rows.is_empty() { return Ok(()); }
    if !cassql_core::det::is_active() && !matches!(stmt, Statement::DropTable { .. } | Statement::Query(_)) {
        let mut wal = engine.wal.lock().unwrap();
        for snap in &snaps {
            wal.append(tid.0, WalRecordType::DropTable {
                table: encode_wal_ddl_payload(String::new(), snap.clone(), Vec::new()),
            })?;
        }
        wal.flush()?;
    }
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps, rows })
}

/// Há DDL não confirmado em `db`? O ROLLBACK dele devolve os objetos pelo nome do banco. Chamar com o catálogo preso.
pub(crate) fn has_open_ddl(engine: &Engine, db: &str) -> bool {
    let in_db = |snap: &[u8]| serde_json::from_slice::<serde_json::Value>(snap)
        .is_ok_and(|s| s["db"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(db)));
    engine.txn.lock().unwrap().other_active_undo(None).iter()
        .any(|e| match e {
            UndoEntry::Ddl { snaps, .. } => snaps.iter().any(|snap| in_db(snap)),
            UndoEntry::Permissions(image) => in_db(image.as_bytes()),
            _ => false,
        })
}

/// DROP e RENAME não esperam com o catálogo preso por um DDL que ainda não gravou sua imagem.
fn database_feature_ddl_in_progress(engine: &Engine, db: &str) -> bool {
    let broker = broker::database_resource(db);
    let clr = clr::feature_resource(db);
    let manager = engine.txn.lock().unwrap().lock_manager().clone();
    manager.has_granted_lock(&broker) || manager.active_locks().iter().any(|lock| lock.status == cassql_txn::LockStatus::Grant
        && lock.mode == LockMode::Exclusive && lock.resource == clr)
}

pub(crate) fn broker_database_in_use(engine: &Engine, db: &str) -> bool {
    engine.txn.lock().unwrap().lock_manager().has_granted_lock(&broker::database_resource(db))
}

/// Objetos cuja imagem o DDL guarda para o ROLLBACK, e se guarda também a lista de schemas. None: outro comando.
#[allow(clippy::type_complexity)]
fn ddl_targets(cur: &str, stmt: &Statement) -> Option<(Vec<(String, String, String)>, bool)> {
    let mut t: Vec<(String, String, String)> = Vec::new();
    let mut schemas = false;
    match stmt {
        Statement::Broker(command) => t.extend(ddl_target(cur, broker::ddl_queue(command)?)),
        Statement::Query(q) => t.extend(ddl_target(cur, query::leftmost_select_into(&q.body)?)),
        Statement::CreateIndex { table, .. } => t.extend(ddl_target(cur, table)),
        Statement::AlterIndex { table, action, .. } if action != "STATISTICS" => t.extend(ddl_target(cur, table)),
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
        Statement::Clr(stmt) => t.extend(clr::ddl_names(cur, stmt)),
        Statement::DropTable { names, .. }
        | Statement::DropView { names, .. }
        | Statement::DropProcedure { names, .. }
        | Statement::DropFunction { names, .. }
        | Statement::DropTrigger { names, .. }
        | Statement::DropSequence { names, .. }
        | Statement::DropType { names, .. } => t.extend(names.iter().filter_map(|o| ddl_target(cur, o))),
        Statement::EnableDisableTrigger { on: Some(table), .. } => t.extend(ddl_target(cur, table)),
        Statement::EnableDisableTrigger { names, .. } => t.extend(names.iter().filter_map(|o| ddl_target(cur, o))),
        Statement::CreateSchema { .. } | Statement::DropSchema { .. } => schemas = true,
        _ => return None,
    }
    Some((t, schemas))
}

/// Imagens para desfazer a troca de nome de um objeto. A tabela é achada pela `storage_key`, que não muda; os demais objetos
/// precisam também da imagem do nome novo, vazia, salvo se a chave continuar a mesma.
pub(crate) fn rename_capture(cat: &CatalogManager, db: &str, schema: &str, name: &str, new_schema: &str, new_name: &str) -> Vec<Vec<u8>> {
    let mut snaps = Vec::new();
    if !(cat.table_exists_in_db(db, schema, name) || schema.eq_ignore_ascii_case(new_schema) && name.eq_ignore_ascii_case(new_name)) {
        // O undo lê ao contrário: o nome antigo volta antes de tirar o novo, sem deixar o id sem dono.
        snaps.push(cat.ddl_capture(db, new_schema, new_name));
    }
    snaps.push(cat.ddl_capture_view_move(db, schema, name));
    snaps
}

/// A visão já está travada. Não espera pelo nome de um gatilho com o catálogo preso.
pub(crate) fn lock_view_triggers(engine: &Engine, tid: Option<TxnId>, cat: &CatalogManager, db: &str, schema: &str, name: &str) -> CasResult<()> {
    if cat.get_view_in_db(db, schema, name).is_some() {
        lock_target_triggers(engine, tid, cat, db, schema, name)?;
    }
    Ok(())
}

fn lock_target_triggers(engine: &Engine, tid: Option<TxnId>, cat: &CatalogManager, db: &str, schema: &str, name: &str) -> CasResult<()> {
    if let Some(tid) = tid.filter(|_| !cassql_core::det::is_active()) {
        let locks = engine.txn.lock().unwrap().lock_manager().clone();
        for trigger in cat.list_triggers_for_table(db, schema, name) {
            let resource = LockResource::Object(format!("{db}.{}.{}", trigger.schema, trigger.name).to_lowercase());
            locks.acquire(tid, resource, LockMode::Exclusive, 0)?;
        }
    }
    Ok(())
}

fn function_temp_error() -> CasError {
    CasError::Sql { number: 2772, message: "Cannot access temporary tables from within a function.".into() }
}

fn function_sequence_error() -> CasError {
    CasError::Sql { number: 11719, message: "NEXT VALUE FOR function is not allowed in check constraints, default objects, computed columns, views, \
        user-defined functions, user-defined aggregates, user-defined table types, sub-queries, common table expressions, derived tables or return statements.".into() }
}

/// A função gravada antes da recusa no `CREATE` só muda a `#temp` criada dentro dela.
fn check_function_temp_write(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    let scope = session.temp_state.function_scope;
    if scope == 0 { return Ok(()); }
    let global = |name: &&ObjectName| name.name().starts_with("##");
    let (names, output): (Vec<ObjectName>, _) = match stmt {
        Statement::Insert { table, output, .. } | Statement::Merge { target: table, output, .. } => (vec![table.clone()], output.as_ref()),
        Statement::Update { ctes, target, from, output, .. } | Statement::Delete { ctes, target, from, output, .. } => {
            (vec![dml_target(engine, session, ctes, target, from)?.0], output.as_ref())
        }
        Statement::TruncateTable { table } | Statement::AlterTable { name: table, .. } | Statement::CreateIndex { table, .. }
        | Statement::AlterIndex { table, .. } | Statement::DropIndex { table: Some(table), .. } => (vec![table.clone()], None),
        Statement::DropTable { names, .. } => (names.clone(), None),
        // A `##temp` não tem escopo: ficaria na sessão de quem chama.
        Statement::CreateTable { name, .. } => (Some(name).filter(global).into_iter().cloned().collect(), None),
        Statement::Query(q) => (query::leftmost_select_into(&q.body).filter(global).into_iter().cloned().collect(), None),
        _ => return Ok(()),
    };
    for name in names.iter().chain(output.and_then(|out| out.into_table.as_ref())) {
        let key = name.name().to_ascii_lowercase();
        if key.starts_with("##") || key.starts_with('#') && session.temp_tables.contains_key(&key) && session.temp_owner(&key) < scope {
            return Err(function_temp_error());
        }
    }
    Ok(())
}

/// A transação condenada não grava nem em `#temp`; a variável de tabela não vai ao log, e pode.
fn ensure_can_write(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    check_function_temp_write(engine, session, stmt)?;
    if !session.readonly_function_tables.is_empty() {
        let (target, output) = match stmt {
            Statement::Insert { table, output, .. } | Statement::Merge { target: table, output, .. } => (Some(table.clone()), output.as_ref()),
            Statement::Update { ctes, target, from, output, .. } | Statement::Delete { ctes, target, from, output, .. } => {
                (Some(dml_target(engine, session, ctes, target, from)?.0), output.as_ref())
            }
            _ => (None, None),
        };
        for name in target.iter().chain(output.and_then(|out| out.into_table.as_ref())) {
            if name.parts.len() == 1 && session.readonly_function_tables.contains(&name.name().to_ascii_lowercase()) {
                return Err(CasError::Sql { number: 10700, message: format!("O parâmetro de tabela '{}' é READONLY.", name.name()) });
            }
        }
    }
    let error = match ensure_session_can_write(engine, session) {
        Err(error @ CasError::Sql { number: 3930, .. }) if engine.is_doomed(session) => error,
        result => return result,
    };
    let variable = |name: &ObjectName| name.parts.len() == 1 && name.name().starts_with('@');
    let memory_output = |output: &Option<OutputClause>| output.as_ref().and_then(|o| o.into_table.as_ref()).is_none_or(variable);
    let in_memory = match stmt {
        Statement::Insert { table: target, output, .. } | Statement::Merge { target, output, .. } => {
            variable(target) && memory_output(output)
        }
        Statement::Update { ctes, target, from, output, .. } | Statement::Delete { ctes, target, from, output, .. } => {
            memory_output(output) && variable(&dml_target(engine, session, ctes, target, from)?.0)
        }
        _ => false,
    };
    if in_memory { Ok(()) } else { Err(error) }
}

pub(crate) fn ensure_session_can_write(engine: &Engine, session: &SessionState) -> CasResult<()> {
    cassql_core::det::ensure_writable()?;
    if engine.is_doomed(session) { Err(uncommittable_txn_error()) } else { Ok(()) }
}

fn exec_non_procedural_inner(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    if stmt.external_name().is_some() { clr::local_only()?; }
    if let Statement::Broker(command) = stmt {
        broker::reject_cluster()?;
        if session.function_depth > 0 {
            return Err(broker::function_error());
        }
        broker::check_target(engine, session, command)?;
    }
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
        | Statement::Clr(_)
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
        | Statement::AlterAuthorization { .. }
        | Statement::DropServerRole { .. }
        | Statement::Permission { .. }
        | Statement::Backup { .. }
        | Statement::Restore { kind: RestoreKind::Database | RestoreKind::Log, .. }
        | Statement::Checkpoint { .. } | Statement::Broker(_) => ensure_can_write(engine, session, stmt)?,
        Statement::Query(q) if query::leftmost_select_into(&q.body).is_some() => {
            ensure_can_write(engine, session, stmt)?;
        }
        _ => {}
    }
    // CTE como alvo: o statement reescrito passa de novo pelo `check_stmt` (UPDATE/DELETE na tabela base)
    if let Some(s) = rewrite_cte_dml(stmt)? {
        return exec_non_procedural_inner(engine, session, &s, raw_sql, out);
    }
    check_write_targets(engine, session, stmt)?;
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
                | Statement::AlterIndex { .. }
                | Statement::DropIndex { .. }
                | Statement::CreateView { .. }
                | Statement::AlterView { .. }
                | Statement::DropView { .. }
                | Statement::CreateSchema { .. }
                | Statement::AlterSchema { .. }
                | Statement::DropSchema { .. }
                | Statement::AlterAuthorization { schema: Some(_), .. }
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
                | Statement::Clr(_)
                | Statement::Broker(_)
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

    if matches!(stmt, Statement::Clr(_)) { return exec_statement(engine, session, stmt, raw_sql, out); }
    if !cassql_core::det::is_active() && (matches!(stmt, Statement::CreateIndex { drop_existing: true, .. })
        || matches!(stmt, Statement::AlterIndex { action, .. } if matches!(action.as_str(), "DISABLE" | "REBUILD"))) {
        return with_dml_txn(engine, session, |_, session| exec_with_object_locks(engine, session, stmt, raw_sql, out));
    }
    if matches!(stmt, Statement::DropView { .. } | Statement::CreateView { .. }) && !cassql_core::det::is_active() {
        return with_dml_txn(engine, session, |_, session| exec_with_object_locks(engine, session, stmt, raw_sql, out));
    }
    if let Statement::DropTable { names, .. } = stmt {
        let has_ledger = {
            let cat = engine.catalog.lock().unwrap();
            names.iter().filter_map(|name| ddl_target(&session.current_db, name))
                .any(|(db, schema, name)| cat.get_table_in_db(&db, &schema, &name).is_some_and(|table| table.ledger.is_some()))
        };
        if has_ledger {
            return with_dml_txn(engine, session, |_, session| exec_with_object_locks(engine, session, stmt, raw_sql, out));
        }
    }
    if let Statement::Query(query) = stmt {
        if let Some(target) = query::leftmost_select_into(&query.body).filter(|target| !session_object(target)) {
            let db = target.database().unwrap_or(&session.current_db);
            if ledger::database_enabled(&engine.catalog.lock().unwrap(), db) {
                return with_dml_txn(engine, session, |_, session| exec_with_object_locks(engine, session, stmt, raw_sql, out));
            }
        }
    }
    exec_with_object_locks(engine, session, stmt, raw_sql, out)
}

fn exec_statement(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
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
        } => exec_insert(engine, session, ctes, table, None, columns, output.as_ref(), source, out),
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
            dml_target(engine, session, ctes, target, from)?,
            None,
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
            dml_target(engine, session, ctes, target, from)?,
            None,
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
        Statement::CreateDatabase { name, ledger, collation, .. } => {
            let collation = collation.as_deref().filter(|_| !cassql_core::det::is_active() || cassql_core::det::is_raft_sql_v2());
            // Sem uma lista completa, nomes desconhecidos não UTF-8 ficam na colação padrão, como na 0.2.3.
            let collation = collation.filter(|name| Collation::uses_utf8(name) || procedural::validate_database_collation(name).is_ok());
            if *ledger {
                ledger::local_only()?;
                ledger::check_enable(engine, session, &session.current_db)?;
            }
            {
                let mut cat = engine.catalog.lock().unwrap();
                sec::check_new_name(engine, &cat, name)?;
                if *ledger {
                    cat.create_ledger_database(name, collation)?;
                } else {
                    cat.create_database_with_options(name, collation, None, None)?;
                }
                engine.query_store.after_create(&cat, name);
            }
            claim_database_name(engine, session, name)?;
            out.message = format!("Database '{}' created.", name);
            Ok(())
        }
        Statement::AttachDatabase { name, files, rebuild_log } => {
            attach::exec_attach(engine, session, name, files, *rebuild_log, out)
        }
        Statement::AlterDatabase { name, action, query_store: Some(change) } => query_store::alter(engine, session, name, action, change, out),
        Statement::AlterDatabase { name, action, .. } => {
            let upper = action.to_ascii_uppercase();
            let words = upper.split_whitespace().collect::<Vec<_>>();
            if words.first() == Some(&"SET") && words.get(1).is_some_and(|word|
                *word == "HONOR_BROKER_PRIORITY" || cassql_catalog::BrokerDatabaseOption::parse(word).is_some()) {
                return procedural::exec_alter_database_w3(engine, session, name, action, out);
            }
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
                if database_feature_ddl_in_progress(engine, name) || has_open_ddl(engine, name)
                    || ledger::has_open_changes(&cat, &engine.txn.lock().unwrap(), name) {
                    return Err(CasError::Sql { number: 3702, message: format!("Cannot drop database \"{name}\" because it is currently in use.") });
                }
                settle_aborts(engine, &mut cat)?;
                let dropped_id = cat.get_database(name).map(|db| db.database_id);
                cat.drop_database(name)?;
                if let Some(id) = dropped_id {
                    clr::invalidate(engine, id);
                    cassql_backup::msbak::PendingBase::forget(&engine.data_dir, id);
                    ledger::after_drop(engine, id);
                    engine.query_store.after_drop(id);
                }
                engine.admin.lock().unwrap().drop_db_access(name);
                let security = engine.auth.drop_database_security(name); // SEC
                if cassql_core::det::is_raft_sql_v3() { security.map_err(deterministic_dml_error)?; }
                // Quem perdeu a chave do serviço de vez ainda precisa poder apagar o banco.
                if let Err(error) = sec::move_database_keys(engine, None, name, cassql_auth::SecurityRename::Moved) {
                    if cassql_core::det::is_raft_sql_v3() { return Err(deterministic_dml_error(error)); }
                    tracing::warn!(database = %name, %error, "Banco apagado, mas as chaves dele continuam em keystore.json");
                    out.push_info(format!("Aviso: o banco '{name}' foi apagado, mas não foi possível separar as chaves e os certificados que ele tinha em \
                        keystore.json. Um banco novo com esse nome só poderá ser criado quando as chaves do servidor abrirem. Veja o motivo no log."));
                }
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
            if !session.current_db.eq_ignore_ascii_case(&canon) {
                clr::invalidate_database(engine, &session.current_db);
            }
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
            ledger: options,
        } => {
            let mut create = |session: &mut SessionState| exec_create_table(engine, session, name, columns, constraints, options.as_ref(), out);
            let db = name.database().unwrap_or(&session.current_db);
            let default_ledger = !session_object(name) && ledger::database_enabled(&engine.catalog.lock().unwrap(), db);
            let result = if default_ledger || options.as_ref().is_some_and(|opt| !opt.disabled) {
                ledger::local_only()?;
                with_dml_txn(engine, session, |_, session| create(session))
            } else {
                create(session)
            };
            // RT: 2714 na origem (ERROR_NUMBER() em TRY/CATCH tambem enxerga).
            result.map_err(|e| match classify_error(&e) {
                (2714, _, _, message) => CasError::Sql { number: 2714, message },
                _ => e,
            })
        },
        Statement::AlterTable { name, actions } => {
            exec_alter_table(engine, session, name, actions, out)
        }
        Statement::DropTable { if_exists, names } => {
            exec_drop_table(engine, session, *if_exists, names, out)
        }
        Statement::CreateIndex {
            unique,
            clustered,
            drop_existing,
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
            *drop_existing,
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
                if cat.get_view_in_db(&db, &schema, obj.name()).is_some() {
                    for trigger in cat.list_triggers_for_table(&db, &schema, obj.name()) {
                        drop_permissions(engine, session.current_txn, &db, PermClass::Object, &format!("{}.{}", trigger.schema, trigger.name))?;
                    }
                    drop_permissions(engine, session.current_txn, &db, PermClass::Object, &format!("{schema}.{}", obj.name()))?;
                }
                cat.drop_view_in_db(&db, &schema, obj.name())?;
            }
            out.message = "View(s) dropped.".into();
            Ok(())
        }
        Statement::CreateSchema { name, authorization } => {
            // exec_with_object_locks mantém a trava dos schemas do banco, também usada pelo DROP USER/ROLE.
            let db = &session.current_db;
            let caller = sec::caller(engine, session);
            let owner = if let Some(owner) = authorization {
                let id = engine.auth.db_principal_id(db, owner).ok_or_else(|| CasError::Sql { number: 15151,
                    message: format!("Cannot find the principal '{owner}', because it does not exist or you do not have permission.") })?;
                if !session.auth_disabled && !engine.auth.is_dbo(&caller, db)
                    && !engine.auth.can_impersonate(&caller, db, owner)
                    && engine.auth.is_db_role_member(&caller, db, owner, None) != Some(true) {
                    return Err(CasError::Sql { number: 15151, message: format!("Cannot assign ownership to '{owner}'.") });
                }
                id
            } else {
                1
            };
            engine
                .catalog
                .lock()
                .unwrap()
                .create_schema_owned(db, name, owner)?;
            out.message = format!("Schema '{}' created.", name);
            Ok(())
        }
        Statement::AlterSchema { name, transfer, is_type } => {
            let db = transfer
                .database()
                .unwrap_or(&session.current_db)
                .to_string();
            let src_schema = transfer.schema().unwrap_or("dbo").to_string();
            let obj_name = transfer.name().to_string();
            let old = (db.as_str(), src_schema.as_str(), obj_name.as_str());
            let ledger = !is_type && ledger::object_is_ledger(&engine.catalog.lock().unwrap(), old.0, old.1, old.2);
            if ledger {
                ledger::check_alter(engine, session, &db)?;
            }
            if !is_type {
                ledger::check_function_in_use(&engine.catalog.lock().unwrap(), old.0, old.1, old.2, 15348)?;
            }
            with_dml_txn(engine, session, |_, session| transfer_schema(engine, session, stmt, old, name, ledger))?;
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
            external,
            ..
        } => exec_create_or_alter_proc(engine, session, *or_alter, false, name, params, external.as_ref(), raw_sql, out),
        Statement::AlterProcedure { name, params, external, .. } => {
            exec_create_or_alter_proc(engine, session, false, true, name, params, external.as_ref(), raw_sql, out)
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
            external,
            null_on_null_input,
            body,
            uses_temp,
            uses_sequence,
            ..
        } => {
            if *uses_sequence { return Err(function_sequence_error()); }
            if *uses_temp { return Err(function_temp_error()); }
            broker::check_function_body(body)?;
            check_table_params(engine, session, params, returns, body)?;
            let db = name.database().unwrap_or(&session.current_db).to_string();
            check_function_effects(engine, session, &db, body)?;
            exec_create_or_alter_func(engine, session, *or_alter, false, name, params, returns, external.as_ref(), *null_on_null_input, body, raw_sql, out)
        }
        Statement::AlterFunction {
            name,
            params,
            returns,
            external,
            null_on_null_input,
            body,
            uses_temp,
            uses_sequence,
            ..
        } => {
            if *uses_sequence { return Err(function_sequence_error()); }
            if *uses_temp { return Err(function_temp_error()); }
            broker::check_function_body(body)?;
            check_table_params(engine, session, params, returns, body)?;
            let db = name.database().unwrap_or(&session.current_db).to_string();
            check_function_effects(engine, session, &db, body)?;
            exec_create_or_alter_func(engine, session, false, true, name, params, returns, external.as_ref(), *null_on_null_input, body, raw_sql, out)
        }
        Statement::DropFunction { if_exists, names } => {
            let mut cat = engine.catalog.lock().unwrap();
            for obj in names {
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                if *if_exists && cat.get_function_in_db(&db, &schema, obj.name()).is_none() {
                    continue;
                }
                ledger::check_function_in_use(&cat, &db, &schema, obj.name(), 3729)?;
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
            external,
            ..
        } => exec_create_or_alter_trigger(
            engine, session, *or_alter, false, name, table, *timing, events, external.as_ref(), raw_sql, out,
        ),
        Statement::AlterTrigger {
            name,
            table,
            timing,
            events,
            external,
            ..
        } => exec_create_or_alter_trigger(
            engine, session, false, true, name, table, *timing, events, external.as_ref(), raw_sql, out,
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
        Statement::Broker(command) => {
            use cassql_sql_parser::BrokerStmt;
            let dropped = match command {
                BrokerStmt::DropContract { name } => Some((PermClass::Contract, name)),
                BrokerStmt::DropMessageType { name } => Some((PermClass::MessageType, name)),
                _ => None,
            };
            if let Some((class, name)) = dropped {
                with_dml_txn(engine, session, |tid, session| {
                    broker::execute(engine, session, command, out)?;
                    drop_permissions(engine, Some(tid), &session.current_db, class, name)
                })
            } else {
                broker::execute(engine, session, command, out)
            }
        }
        Statement::Clr(stmt) => clr::exec_ddl(engine, session, stmt, out),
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
        | Statement::AlterAuthorization { .. }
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
                engine.wal.lock().unwrap().resolve_aborts()?;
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
        } => {
            let db = database.as_deref().unwrap_or(&session.current_db);
            exec_restore(engine, session, *kind, database.as_deref(), from_disk, options, out)?;
            if matches!(kind, RestoreKind::Database | RestoreKind::Log) {
                clr::invalidate_database(engine, db);
                clr::restore_warnings(engine, db, out);
            }
            Ok(())
        }
        // RT: ENABLE/DISABLE TRIGGER name[,..] ON table | ALL ON table
        Statement::EnableDisableTrigger { enable, names, on } => {
            let mut cat = engine.catalog.lock().unwrap();
            if let Some(tbl) = on {
                let db = tbl.database().unwrap_or(&session.current_db).to_string();
                let schema = tbl.schema().unwrap_or("dbo").to_string();
                let triggers = cat.list_triggers_for_table(&db, &schema, tbl.name());
                let missing = names.iter().find(|n| !triggers.iter().any(|t| n.name().eq_ignore_ascii_case(&t.name)));
                let no_table = !cat.table_exists_in_db(&db, &schema, tbl.name()) && cat.get_view_in_db(&db, &schema, tbl.name()).is_none();
                if let Some(name) = missing.or(no_table.then_some(tbl)) {
                    return Err(CasError::Sql {
                        number: 1088,
                        message: format!("Cannot find the object \"{}\" because it does not exist or you do not have permissions.", name.full_name()),
                    });
                }
                for t in triggers {
                    if names.is_empty() || names.iter().any(|n| n.name().eq_ignore_ascii_case(&t.name)) {
                        cat.set_trigger_disabled(&db, &t.schema, &t.name, !*enable)?;
                    }
                }
            }
            out.message = if *enable { "Trigger(s) enabled." } else { "Trigger(s) disabled." }.into();
            Ok(())
        }
        Statement::AlterIndex { name, table, action } => exec_alter_index(engine, session, name.as_deref(), table, action, out),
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
                clr: None,
            };
            if let Some((cdefs, cons)) = table {
                let (mut cols, cons) = convert_column_defs(&schema, name.name(), cdefs, cons);
                apply_alias_types(&cat, &db, cdefs, &mut cols)?;
                for ty in cols.iter().filter_map(|col| col.clr_type.as_ref()) { clr::authorize_type_in(engine, session, &cat, ty)?; }
                validate_udt_keys(name.name(), &cols, &cons)?;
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
            for obj in names {
                let mut cat = engine.catalog.lock().unwrap();
                let db = obj.database().unwrap_or(&session.current_db).to_string();
                let schema = obj.schema().unwrap_or("dbo").to_string();
                let ut = cat.get_user_type_in_db(&db, &schema, obj.name());
                if *if_exists && ut.is_none() {
                    continue;
                }
                let is_clr = ut.is_some_and(|ut| ut.clr.is_some());
                if is_clr { clr::udt_local_only()?; }
                // RT2: tipo (tabela) usado por parametro de procedure/funcao => 3732.
                let tn = obj.name().to_ascii_lowercase();
                let uses = |tname: &str| {
                    let t = tname.replace(['[', ']'], "").to_ascii_lowercase();
                    if is_clr {
                        let (db_dep, schema_dep, name_dep) = eval::resolve_three_part_str(&db, &t);
                        return db_dep.eq_ignore_ascii_case(&db) && schema_dep.eq_ignore_ascii_case(&schema) && name_dep == tn;
                    }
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
                            .find(|f| f.params.iter().any(|x| uses(&x.type_name)) || (is_clr && uses(&f.return_type)))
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
                drop(cat);
                drop_permissions(engine, session.current_txn, &db, PermClass::Type, &format!("{schema}.{}", obj.name()))?;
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

fn transfer_schema(engine: &Engine, session: &SessionState, stmt: &Statement,
    (db, schema, name): (&str, &str, &str), target: &str, ledger: bool,
) -> CasResult<()> {
    // As FKs que apontam para a tabela mudam junto.
    let referencing = |cat: &CatalogManager| -> Vec<TableMeta> {
        cat.tables_in_db(db).filter(|t| t.constraints.iter().any(|c| matches!(&c.kind,
            ConstraintKind::ForeignKey { ref_schema, ref_table, .. }
                if ref_schema.eq_ignore_ascii_case(schema) && ref_table.eq_ignore_ascii_case(name)
        ))).cloned().collect()
    };
    let mut names = vec![(db.into(), schema.into(), name.into()), (db.into(), target.into(), name.into())];
    if ledger { names.push((db.into(), String::new(), String::new())); }
    let locked = std::cell::RefCell::new(Vec::new());
    let _locks = lock_objects(engine, session, &names, |cat| {
        let mut keys: Vec<_> = referencing(cat).into_iter().map(|t| t.storage_key).collect();
        keys.extend(cat.storage_key_for(db, schema, name));
        keys.sort_unstable();
        keys.dedup();
        locked.replace(keys.clone());
        keys
    })?;
    if sec::permissions_outdated(engine, session) {
        sec::check_stmt(engine, session, stmt)?;
    }
    if matches!(stmt, Statement::AlterSchema { is_type: true, .. }) {
        let moves = !schema.eq_ignore_ascii_case(target);
        // A sobra no destino sai antes; a permissão de um tipo que já está lá fica.
        if moves && engine.catalog.lock().unwrap().get_user_type_in_db(db, target, name).is_none() {
            drop_permissions(engine, session.current_txn, db, PermClass::Type, &format!("{target}.{name}"))?;
        }
        let mut cat = engine.catalog.lock().unwrap();
        with_catalog_undo(engine, session.current_txn, &mut cat,
            |cat| [target, schema].map(|schema| cat.ddl_capture_beside_table(db, schema, name)).to_vec(),
            |cat| cat.transfer_object_schema_in_db(db, target, schema, name, true))?;
        if moves {
            drop_permissions(engine, session.current_txn, db, PermClass::Type, &format!("{schema}.{name}"))?;
        }
        return Ok(());
    }
    let capture = |cat: &CatalogManager| {
        let mut snaps = rename_capture(cat, db, schema, name, target, name);
        snaps.extend(referencing(cat).iter().filter(|t| !t.schema.eq_ignore_ascii_case(schema) || !t.name.eq_ignore_ascii_case(name))
            .map(|t| cat.ddl_capture(db, &t.schema, &t.name)));
        snaps
    };
    let mut cat = engine.catalog.lock().unwrap();
    if ledger::object_is_ledger(&cat, db, schema, name) {
        if !ledger { return Err(ledger::error(1222, "Objeto Ledger mudou durante ALTER SCHEMA. Repita o comando.")); }
        ledger::check_alter(engine, session, db)?;
        let tid = session.current_txn.ok_or_else(|| ledger::error(1222, "Objeto Ledger mudou durante ALTER SCHEMA. Repita o comando."))?;
        let Statement::AlterSchema { transfer, .. } = stmt else { unreachable!() };
        if transfer.parts.len() > 2 || matches!(target.to_ascii_lowercase().as_str(), "sys" | "information_schema") {
            return Err(ledger::error(15151, "ALTER SCHEMA requer um schema de usuário no banco atual."));
        }
        if referencing(&cat).iter().any(|t| !locked.borrow().contains(&t.storage_key)) {
            return Err(ledger::error(1222, "Uma chave estrangeira mudou durante ALTER SCHEMA. Repita o comando."));
        }
        let snaps = capture(&cat);
        return ledger::transfer_schema(engine, tid, &mut cat, (db, schema, name), target, snaps);
    }
    lock_view_triggers(engine, session.current_txn.or(_locks.own), &cat, db, schema, name)?;
    drop(cat);
    forget_permissions(engine, session.current_txn, &names)?;
    let mut cat = engine.catalog.lock().unwrap();
    with_catalog_undo(engine, session.current_txn, &mut cat, capture, |cat| {
        cat.transfer_object_schema_in_db(db, target, schema, name, false)
    })?;
    if !schema.eq_ignore_ascii_case(target) {
        drop_permissions(engine, session.current_txn, db, PermClass::Object, &format!("{schema}.{name}"))?;
    }
    Ok(())
}

// ============================================================================
// ACID Transaction Operations
// ============================================================================

fn begin_session_txn(engine: &Engine, session: &SessionState, sql_transaction: bool) -> CasResult<TxnId> {
    begin_sql_txn(engine, session, sql_transaction, false)
}

fn begin_sql_txn(engine: &Engine, session: &SessionState, sql_transaction: bool, raft_local: bool) -> CasResult<TxnId> {
    if cassql_core::det::is_local_query() { return Err(raft_read_mutation()); }
    match change_set::leader() {
        Some(leader) if sql_transaction => leader.begin(engine, &mut || open_txn(engine, session, true, true)),
        leader => open_txn(engine, session, sql_transaction, raft_local || leader.is_some()),
    }
}

fn open_txn(engine: &Engine, session: &SessionState, sql_transaction: bool, raft_local: bool) -> CasResult<TxnId> {
    let (isolation, xact_abort) = if sql_transaction {
        (session.isolation_level, session.xact_abort)
    } else {
        (IsolationLevel::ReadCommitted, false)
    };
    let txn = engine.txn.lock().unwrap();
    if raft_local && !txn.local_id_available_for_raft() {
        return Err(CasError::Storage("Faixa local de transações Raft esgotada; reabra o motor.".into()));
    }
    let tid = txn.begin_with_options(isolation, xact_abort, session.deadlock_priority);
    txn.lock_manager().register_session(tid, session.session_id);
    if sql_transaction {
        let begin = engine.wal.lock().unwrap().append(tid.0, WalRecordType::Begin);
        if let Err(error) = begin {
            txn.rollback(tid)?;
            return Err(error);
        }
    }
    drop(txn);
    engine.txn_spid.lock().unwrap().insert(tid.0, session.session_id as i32);
    Ok(tid)
}

fn exec_begin_tran(
    engine: &Engine,
    session: &mut SessionState,
    out: &mut ExecResult,
) -> CasResult<()> {
    if let Some(tid) = session.current_txn {
        let level = engine.txn.lock().unwrap().begin_nested(tid).map_err(deterministic_dml_error)?;
        session.trancount = level as usize;
    } else {
        let tid = begin_session_txn(engine, session, true)?;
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
    let committed = commit_sql(engine, session, tid);
    if committed.as_ref().is_err_and(|error| change_set::leader().is_some()
        && (change_set::undecided(error) || engine.txn.lock().unwrap().state(tid) != Some(cassql_txn::TxnState::Active))) {
        session.undo_session_txn();
        session.current_txn = None;
        session.trancount = 0;
    }
    session.trancount = committed.map_err(deterministic_dml_error)?;
    if session.trancount == 0 {
        session.ended_txn.get_or_insert((tid, true));
        session.current_txn = None;
        session.temp_state.undo.clear();
    }
    out.message = "Committed.".into();
    Ok(())
}

/// Protocolo WAL: a página suja só vai ao disco depois do log; se ele falhar, ela fica no cache.
fn set_wal_hook(storage: &mut cassql_storage::StorageManager, wal: &Arc<Mutex<WalManager>>) {
    let failed = wal.lock().unwrap().failure_flag();
    let wal = wal.clone();
    storage.set_pre_write_hook(
        Arc::new(move || wal.lock().map_err(|_| CasError::Storage("WAL lock poisoned".into()))?.flush()),
        failed,
    );
}

const WAL_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;

/// COMMIT pedido pela sessão. No líder, o nível externo só termina quando o log confirma.
fn commit_sql(engine: &Engine, session: &mut SessionState, tid: TxnId) -> CasResult<usize> {
    let Some(leader) = change_set::leader() else { return commit_durable(engine, session, tid) };
    if engine.txn.lock().unwrap().trancount(tid) > 1 { return commit_durable(engine, session, tid); }
    leader.commit(engine, session, tid)?;
    session.raft_identity_resets.clear();
    session.raft_reset_savepoints.clear();
    Ok(0)
}

fn commit_durable(engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<usize> {
    let mut cat = engine.catalog.lock().unwrap();
    let txn = engine.txn.lock().unwrap();
    let dropped = txn.dropped_storage(tid);
    let changes = txn.ledger_changes_for_commit(tid);
    let attempt = if !changes.is_empty() {
        let mark = txn.undo_mark(tid);
        let since = engine.wal.lock().unwrap().next_lsn();
        Some((mark, since))
    } else { None };
    // Com catálogo preso, ninguém lê o ordinal provisório nem prepara o próximo COMMIT.
    let prepared = if changes.is_empty() { Ok(Vec::new()) } else {
        engine.ledger.lock().unwrap().prepare(engine, &mut cat, &txn, tid, session, changes)
    };
    let result = prepared.and_then(|prepared| txn.commit_with(tid, || {
        engine.wal.lock().unwrap().flush()?;
        cat.storage().commit_catalog()?;
        cat.storage().commit_flush()?;
        cat.flush_pending()?;
        if attempt.is_some() { cat.flush_catalog_before_wal_cut()?; }
        let mut wal = engine.wal.lock().unwrap();
        let result = wal.commit(tid.0);
        if wal.ensure_ready().is_err() {
            cat.storage().require_recovery();
        }
        result
    }).map(|()| prepared));
    match result {
        Ok(prepared) if !prepared.is_empty() => engine.ledger.lock().unwrap().confirm(prepared),
        Ok(_) => {}
        Err(error) => {
            if let Some((mark, since)) = attempt {
                if engine.wal.lock().unwrap().ensure_writable().is_ok() {
                    let entries = txn.rollback_since(tid, mark)?;
                    drop(txn);
                    let undone = apply_undo_entries(engine, tid, &mut cat, entries)
                        .and_then(|()| cat.storage().commit_flush())
                        .and_then(|()| {
                            let mut wal = engine.wal.lock().unwrap();
                            wal.append(tid.0, WalRecordType::RollbackTo { name: "\u{1}ledger_commit".into(), since: Some(since) })?;
                            wal.flush()
                        });
                    if let Err(undo_error) = undone {
                        engine.wal.lock().unwrap().require_recovery("Falha ao desfazer o COMMIT Ledger.".into());
                        cat.storage().require_recovery();
                        engine.txn.lock().unwrap().mark_uncommittable(tid)?;
                        return Err(undo_error);
                    }
                } else {
                    cat.storage().require_recovery();
                    txn.mark_uncommittable(tid)?;
                }
            }
            return Err(error);
        }
    }
    let remaining = txn.trancount(tid) as usize;
    if remaining == 0 {
        broker::finish_transaction(engine, &mut cat, tid, true)?;
        cat.storage().free_replaced_lobs(tid);
        // O commit já é definitivo: o que sobrar aqui é apagado na próxima recuperação.
        for key in dropped {
            if let Err(e) = cat.storage().drop_table(&key) {
                if cassql_core::det::is_raft_sql_v3() { return Err(deterministic_dml_error(e)); }
                tracing::warn!(error = %e, "Falha ao apagar as linhas antigas depois do ALTER TABLE");
            }
        }
    }
    if remaining == 0 && cassql_core::det::is_active() {
        cat.storage().commit_raft_deletes(tid)?;
    }
    if remaining == 0 && !cassql_core::det::is_active() {
        // O commit já é definitivo. Falha de manutenção não autoriza repetir o lote.
        let checkpoint = (|| -> CasResult<()> {
            let active = txn.active_txns();
            let marked = cat.storage_ref().is_new_format();
            let reusable = if marked { cat.reusable_table_keys() } else { BTreeSet::new() };
            let many_empty = cat.storage_ref().empty_page_candidates(&reusable) >= 1000;
            let should_cut = {
                let wal = engine.wal.lock().unwrap();
                let threshold = many_empty || wal.len_bytes() > WAL_CHECKPOINT_BYTES;
                if active.is_empty() {
                    cat.can_clear_new_format() || threshold
                } else {
                    marked && wal.partial_cut_ready() && threshold
                }
            };
            if should_cut {
                engine.wal.lock().unwrap().flush()?;
                cat.flush_pending()?;
                cat.storage().commit_catalog()?;
                cat.storage().checkpoint()?;
                cat.flush_catalog_before_wal_cut()?;
                let mut wal = engine.wal.lock().unwrap();
                wal.resolve_aborts()?;
                let cited = if active.is_empty() {
                    wal.truncate()?;
                    BTreeSet::new()
                } else {
                    wal_page_references(&wal.truncate_keeping(&active)?)?
                };
                drop(wal);
                if !reusable.is_empty() {
                    cat.storage().collect_free_pages(&reusable, &cited)?;
                }
                if active.is_empty() { cat.clear_new_format_after_full_cut()?; }
            }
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
    if cassql_core::det::captures_raft_v4_counters() {
        session.raft_reset_savepoints.push((name.to_owned(), session.raft_identity_resets.clone()));
    }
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
    broker::save_receive_state(engine, tid, name);
    session.temp_state.undo.push(TempUndo { name: Some(name.to_owned()), ..TempUndo::default() });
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
            engine.wal.lock().unwrap().ensure_writable()?;
            if !cassql_core::det::is_active() && engine.is_doomed(session) {
                return Err(CasError::Sql { number: 3931, message: "The current transaction cannot be committed and cannot be rolled back to a savepoint. Roll back the entire transaction.".into() });
            }
            let entries = engine.txn.lock().unwrap().rollback_to(tid, &exact_name).map_err(deterministic_dml_error)?;
            if let Some(index) = session.raft_reset_savepoints.iter().rposition(|(name, _)| name == &exact_name) {
                session.raft_identity_resets.clone_from(&session.raft_reset_savepoints[index].1);
                session.raft_reset_savepoints.truncate(index + 1);
            }
            if let Some(index) = session.temp_state.undo.iter().rposition(|undo| undo.name.as_deref() == Some(&exact_name)) {
                session.restore_temp_tables(index);
                session.temp_state.undo.push(TempUndo { name: Some(exact_name.clone()), ..TempUndo::default() });
            }
            apply_undo_entries(engine, tid, &mut cat, entries)?;
            cat.storage().commit_flush().map_err(deterministic_dml_error)?;
            // O RollbackTo tira o DDL do plano da recuperação: o catálogo tem de estar gravado antes, mesmo que o DDL tenha
            // sido desfeito numa tentativa anterior, que falhou ao gravá-lo.
            if !cassql_core::det::is_active() {
                cat.flush_ddl()?;
            }
            engine.wal.lock().unwrap().append(tid.0, WalRecordType::RollbackTo { name: exact_name, since: Some(0) })?;
            engine.wal.lock().unwrap().flush()?;
            broker::rollback_receive_state(engine, tid, sp_name);
            out.message = format!("Rolled back to savepoint '{}'.", sp_name);
            return Ok(());
        }
        if cassql_core::det::is_active() {
            return Err(CasError::Sql { number: 6401, message: "Savepoint não encontrado na transação Raft.".into() });
        }
    }

    // Full rollback of entire transaction
    let done = rollback_full_txn(engine, tid);
    // A falha no log pode vir depois do aborto: a sessão acompanha o gerenciador.
    if done.is_ok() || engine.txn.lock().unwrap().state(tid) != Some(cassql_txn::TxnState::Active) {
        session.ended_txn.get_or_insert((tid, false));
        session.undo_session_txn();
        session.current_txn = None;
        session.trancount = 0;
    }
    done?;
    out.message = "Rolled back.".into();
    Ok(())
}

fn rollback_full_txn(engine: &Engine, tid: TxnId) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    // Sem como gravar o desfazer, a transação fica aberta, com as travas, até a recuperação.
    engine.wal.lock().unwrap().ensure_writable()?;
    let entries = engine.txn.lock().unwrap().rollback(tid).map_err(deterministic_dml_error)?;
    apply_undo_entries(engine, tid, &mut cat, entries)?;
    broker::finish_transaction(engine, &mut cat, tid, false)?;
    // PERF: o desfazer ja esta em disco antes do registro Abort (sem isso, linhas nao confirmadas ja evictadas para o
    // arquivo de dados ficariam sem undo na recuperacao, pois uma transacao Abort nao e desfeita de novo).
    if cassql_core::det::is_active() {
        cat.storage().commit_flush().map_err(deterministic_dml_error)?;
        engine.wal.lock().unwrap().abort(tid.0).map_err(deterministic_dml_error)?;
    } else {
        engine.wal.lock().unwrap().defer_abort(tid.0);
        let saved = cat.storage().commit_flush()
            .and_then(|()| cat.flush_ddl())
            .and_then(|()| engine.wal.lock().unwrap().resolve_aborts());
        if let Err(error) = saved {
            engine.wal.lock().unwrap().ensure_writable()?;
            // Desfeita por inteiro: sem o Abort, uma queda desfaz de novo; o próximo a confirmar o grava antes.
            tracing::warn!(%error, "ROLLBACK ainda não gravado");
            return Ok(());
        }
    }
    cat.storage().free_replaced_lobs(tid);
    Ok(())
}

fn deterministic_dml_error(error: CasError) -> CasError {
    if cassql_core::det::is_active() && !matches!(error, CasError::Storage(_) | CasError::Io(_)) {
        return CasError::Storage(format!("Falha de integridade na transação Raft: {error}"));
    }
    error
}

fn raft_user_dml_error(error: CasError) -> CasError {
    if cassql_core::det::is_raft_sql_v3() && matches!(error, CasError::Sql { number: 1222 | 1701 | 1702 | 1904 | 1946 | 2601 | 2627 | 2628 | 8152 | 8115, .. }) {
        return error;
    }
    deterministic_dml_error(error)
}

/// Devolve a linha que excluiu.
fn undo_insert_strict(cat: &mut CatalogManager, table: &str, rid: RowId) -> CasResult<Vec<u8>> {
    let missing = || CasError::Storage(format!("Linha ausente no undo de INSERT em {table}: {rid:?}"));
    let raw = cat.storage_ref().get_row(rid).map_err(deterministic_dml_error)?.ok_or_else(missing)?;
    let values: Vec<SqlValue> = serde_json::from_slice(&raw)
        .map_err(|error| deterministic_dml_error(error.into()))?;
    let storage = cat.storage();
    storage.maintain_indexes_on_delete(table, &values, rid).map_err(deterministic_dml_error)?;
    if !storage.delete_row(table, rid).map_err(deterministic_dml_error)? {
        return Err(missing());
    }
    Ok(raw)
}

/// Registro da linha que passou de `before`, em `from`, para `after`, em `to`.
fn wal_update(table: &str, from: RowId, to: RowId, before: Vec<u8>, after: Vec<u8>) -> WalRecordType {
    let table = table.to_string();
    if from == to {
        return WalRecordType::Update { table, page_id: from.page_id, slot_id: from.slot_id, before, after };
    }
    WalRecordType::Relocate {
        table, from_page_id: from.page_id, from_slot_id: from.slot_id, to_page_id: to.page_id, to_slot_id: to.slot_id, before, after,
    }
}

type RowRemap = (String, (u64, u16), (u64, u16));
type SavedTableRows = (String, Vec<(u64, u16, Vec<u8>)>);

/// Desfazer isto muda o catálogo?
fn undoes_ddl(entries: &[UndoEntry]) -> bool {
    entries.iter().any(|e| matches!(e, UndoEntry::Ddl { .. } | UndoEntry::CreateTable { .. }))
}

fn apply_undo_entries(engine: &Engine, tid: TxnId, cat: &mut CatalogManager, entries: Vec<UndoEntry>) -> CasResult<()> {
    let raft = cassql_core::det::is_active();
    // Desfazer só linhas não muda o catálogo, e soltar a gravação o regravaria.
    let held = !raft && undoes_ddl(&entries);
    if held {
        // O catálogo é gravado depois, por `flush_ddl`: um arquivo preso não interrompe o desfazer.
        cat.hold_persist(true)?;
    }
    let undone = apply_undo_steps(engine, tid, cat, entries);
    if held {
        if let Err(error) = cat.hold_persist(false) {
            tracing::warn!(%error, "Catálogo pendente depois do ROLLBACK");
        }
    }
    if let Err(error) = &undone {
        let mut wal = engine.wal.lock().unwrap();
        if !raft || wal.ensure_writable().is_err() {
            // A transação já não esconde o que falta desfazer: nem a leitura pode seguir.
            tracing::error!(%error, "ROLLBACK interrompido");
            wal.require_recovery("ROLLBACK interrompido. Reinicie o motor para recuperar.".into());
            if !raft {
                cat.storage().require_recovery();
            }
        }
    }
    undone.map(|databases| {
        // O catálogo só volta a ficar disponível depois que o desfazer e a invalidação terminam.
        for database in databases { clr::invalidate(engine, database); }
    })
}

/// Replays `UndoEntry`s (already in reverse chronological order) against `StorageManager`
/// and maintains B-Tree indexes so rolled-back data is truly reverted on disk!
/// Cada passo vai ao WAL como qualquer outra mudança: uma queda no meio, ou depois, encontra as linhas onde elas estão.
fn apply_undo_steps(engine: &Engine, tid: TxnId, cat: &mut CatalogManager, mut entries: Vec<UndoEntry>) -> CasResult<BTreeSet<i32>> {
    let log = |record: WalRecordType| engine.wal.lock().unwrap().append(tid.0, record).map(|_| ());
    let inserted = |table: &str, rid: RowId, data: Vec<u8>| {
        log(WalRecordType::Insert { table: table.to_string(), data, rid: Some((rid.page_id, rid.slot_id)) })
    };
    let deleted = |table: String, rid: RowId, before: Vec<u8>| {
        log(WalRecordType::Delete { table, page_id: rid.page_id, slot_id: rid.slot_id, before })
    };
    // RT2: desfazer DELETE/UPDATE pode trocar o RowId da linha; as entradas restantes (e as do log da
    // transacao) que apontam para o RowId antigo sao reapontadas, senao a mesma linha tratada duas vezes
    // na transacao deixa fantasma / imagem errada.
    let mut remaps: Vec<RowRemap> = Vec::new();
    let mut local_remaps = UndoRowRemaps::default();
    let mut clr_databases = BTreeSet::new();
    let raft = cassql_core::det::is_active();
    entries.reverse();
    while let Some(mut entry) = entries.pop() {
        if !raft {
            match &mut entry {
                UndoEntry::Insert { table, page_id, slot_id }
                | UndoEntry::Update { table, page_id, slot_id, .. }
                | UndoEntry::Delete { table, page_id, slot_id, .. } => {
                    (*page_id, *slot_id) = resolve_undo_row(&local_remaps, table, (*page_id, *slot_id));
                }
                _ => {}
            }
        }
        match entry {
            // Tabela que já não existe não tem linha a desfazer.
            UndoEntry::Insert { ref table, .. } | UndoEntry::Update { ref table, .. } | UndoEntry::Delete { ref table, .. }
                if !cassql_core::det::is_active() && !cat.storage_ref().has_table(table) => {}
            UndoEntry::Insert { table, page_id, slot_id } if cassql_core::det::is_active() => {
                let rid = RowId::new(page_id, slot_id);
                let raw = undo_insert_strict(cat, &table, rid)?;
                deleted(table, rid, raw)?;
            }
            UndoEntry::Update { table, page_id, slot_id, old_row } if cassql_core::det::is_active() => {
                let rid = RowId::new(page_id, slot_id);
                let raw = cat.storage_ref().get_row(rid).map_err(deterministic_dml_error)?
                    .ok_or_else(|| CasError::Storage("linha ausente no undo de UPDATE Raft".into()))?;
                let current: Vec<SqlValue> = serde_json::from_slice(&raw)?;
                cat.storage().maintain_indexes_on_delete(&table, &current, rid).map_err(deterministic_dml_error)?;
                let values: Vec<SqlValue> = serde_json::from_slice(&old_row)?;
                let restored = cat.storage().update_row(&table, rid, old_row.clone()).map_err(deterministic_dml_error)?;
                log(wal_update(&table, rid, restored, raw, old_row))?;
                cat.storage().restore_index_row(&table, &values, restored).map_err(deterministic_dml_error)?;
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
                inserted(&table, rid, old_row)?;
                cat.storage().restore_index_row(&table, &values, rid).map_err(deterministic_dml_error)?;
            }
            UndoEntry::Insert {
                table,
                page_id,
                slot_id,
            } => {
                let rid = RowId::new(page_id, slot_id);
                if let Some(raw) = cat.storage_ref().get_row(rid)? {
                    if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                        cat.storage().maintain_indexes_on_delete(&table, &vals, rid)?;
                    }
                    if cat.storage().delete_row(&table, rid)? {
                        deleted(table, rid, raw)?;
                    }
                }
            }
            UndoEntry::Update {
                table,
                page_id,
                slot_id,
                old_row,
            } => {
                let rid = RowId::new(page_id, slot_id);
                let cur = cat.storage_ref().get_row(rid)?.unwrap_or_default();
                if let Ok(cur_vals) = serde_json::from_slice::<Vec<SqlValue>>(&cur) {
                    cat.storage().maintain_indexes_on_delete(&table, &cur_vals, rid)?;
                }
                let new_rid = cat.storage().update_row(&table, rid, old_row.clone())?;
                log(wal_update(&table, rid, new_rid, cur, old_row.clone()))?;
                if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(&old_row) {
                    cat.storage().restore_index_row(&table, &old_vals, new_rid)?;
                }
                if new_rid != rid {
                    record_undo_row_move(&mut local_remaps, table, (page_id, slot_id), (new_rid.page_id, new_rid.slot_id));
                }
            }
            UndoEntry::Delete { table, page_id, slot_id, old_row } => {
                let new_rid = cat.storage().insert_row_returning_id(&table, old_row.clone())?;
                inserted(&table, new_rid, old_row.clone())?;
                if let Ok(old_vals) = serde_json::from_slice::<Vec<SqlValue>>(&old_row) {
                    cat.storage().restore_index_row(&table, &old_vals, new_rid)?;
                }
                if new_rid != RowId::new(page_id, slot_id) {
                    record_undo_row_move(&mut local_remaps, table, (page_id, slot_id), (new_rid.page_id, new_rid.slot_id));
                }
            }
            UndoEntry::CreateTable { schema, table } => {
                let database = cat.current_database().to_owned();
                if schema.eq_ignore_ascii_case("sys") && cat.get_internal_table(&database, &table).is_some() {
                    cat.drop_internal_table(&database, &table)?;
                } else {
                    cat.drop_table(&schema, &table)?;
                }
            }
            UndoEntry::DropTable { .. } => {}
            UndoEntry::Permissions(image) => engine.auth.restore_permissions(&image)?,
            UndoEntry::Ledger(_) => {}
            UndoEntry::Ddl { snaps, rows } => {
                for snap in snaps.iter().rev() {
                    let r = cat.ddl_restore(snap)?;
                    clr_databases.extend(r.clr_database_id);
                    if let Some(key) = &r.replaced {
                        if cat.storage_ref().has_table(key) {
                            if let Err(error) = cat.storage().drop_table(key) {
                                if cassql_core::det::is_raft_sql_v3() { return Err(deterministic_dml_error(error)); }
                                // Só a gravação falhou: a memória está certa e o catálogo é gravado depois.
                                if cat.storage().ensure_writable().is_err() { return Err(error); }
                                tracing::warn!(%error, table = %key, "Falha ao remover armazenamento no ROLLBACK");
                            }
                        }
                    }
                    if let Some(t) = r.table {
                        engine.perf_keys.lock().unwrap().retain(|_, keys| keys.table != t.storage_key);
                        for (tb, o, n) in rebuild_after_ddl_restore(cat, &t, &rows, r.recreated)? {
                            let (from, to) = (RowId::new(o.0, o.1), RowId::new(n.0, n.1));
                            if let Some(raw) = cat.storage_ref().get_row(to)? {
                                log(wal_update(&tb, from, to, raw.clone(), raw))?;
                            }
                            if raft {
                                undo_remap(&mut entries, &tb, o, n);
                                remaps.push((tb, o, n));
                            } else { record_undo_row_move(&mut local_remaps, tb, o, n); }
                        }
                    }
                }
            }
        }
    }
    cat.storage().keep_replaced_lobs(tid);
    if !remaps.is_empty() {
        let txn = engine.txn.lock().unwrap();
        let active = txn.state(tid) == Some(cassql_txn::TxnState::Active);
        for (t, o, n) in remaps {
            txn.remap_undo_rows(tid, &t, o, n);
            if active {
                // Desfez só até o savepoint: a linha mudou de RowId e continua sendo desta transação.
                txn.lock_manager().acquire(tid, LockResource::Row(t, n.0, n.1), LockMode::Exclusive, 0)?;
            }
        }
    }
    if !local_remaps.is_empty() {
        let txn = engine.txn.lock().unwrap();
        txn.remap_undo_rows_with(tid, |table, rid| resolve_undo_row(&local_remaps, table, rid));
        if txn.state(tid) == Some(cassql_txn::TxnState::Active) {
            for (table, rows) in &local_remaps {
                for &(page, slot) in rows.values().filter(|rid| !rows.contains_key(rid)) {
                    txn.lock_manager().acquire(tid, LockResource::Row(table.clone(), page, slot), LockMode::Exclusive, 0)?;
                }
            }
        }
    }
    Ok(clr_databases)
}

type UndoRowRemaps = HashMap<String, HashMap<(u64, u16), (u64, u16)>>;

fn resolve_undo_row(remaps: &UndoRowRemaps, table: &str, mut row: (u64, u16)) -> (u64, u16) {
    if let Some(rows) = remaps.get(table) {
        while let Some(&next) = rows.get(&row) { row = next; }
    }
    row
}

fn record_undo_row_move(remaps: &mut UndoRowRemaps, table: String, old: (u64, u16), new: (u64, u16)) {
    debug_assert_ne!(resolve_undo_row(remaps, &table, new), old);
    remaps.entry(table).or_default().insert(old, new);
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

/// RT2: apos restaurar uma tabela cujo storage foi recriado vazio (DROP TABLE desfeito):
/// reinsere as linhas guardadas e reconstroi os indices B-Tree a partir do catalogo.
fn rebuild_after_ddl_restore(
    cat: &mut CatalogManager,
    t: &TableMeta,
    rows: &[SavedTableRows],
    recreated: bool,
) -> CasResult<Vec<RowRemap>> {
    let mut remaps = Vec::new();
    let mut created_any = false;
    let indexes: Vec<_> = t.indexes.iter().filter_map(|idx| t.storage_index(idx)).collect();
    for im in cat.storage_ref().list_table_indexes(&t.storage_key) {
        // Tabela recriada: índice que restou é de uma queda no meio do DROP e aponta para as linhas antigas.
        if recreated || !indexes.iter().any(|index| index.name == im.name && index.same_definition(&im)) {
            let _ = cat.storage().drop_index(&im.name);
        }
    }
    for sm in indexes {
        if !recreated && cat.storage_ref().get_index(&sm.name).is_some() {
            continue;
        }
        created_any = true;
        let name = sm.name.clone();
        if let Err(error) = cat.storage().create_index(sm) {
            // Sem gravar o `indexes.json` o índice fica em memória e é preenchido abaixo.
            if cat.storage_ref().get_index(&name).is_none() {
                return Err(error);
            }
        }
    }
    if recreated {
        if let Some((_, rs)) = rows.iter().find(|(k, _)| *k == t.storage_key) {
            for (op, os, raw) in rs {
                let rid = cat.storage().insert_row_returning_id(&t.storage_key, raw.clone())?;
                if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(raw) {
                    cat.storage().restore_index_row(&t.storage_key, &vals, rid)?;
                }
                if (rid.page_id, rid.slot_id) != (*op, *os) {
                    remaps.push((t.storage_key.clone(), (*op, *os), (rid.page_id, rid.slot_id)));
                }
            }
        }
    // Tabela já ilegível recusa a consulta pelo índice; qualquer outra falha deixaria o índice respondendo sem linhas.
    } else if created_any && !cat.storage_ref().is_unreadable(&t.storage_key) {
        for (rid, raw) in cat.storage_ref().scan_rows_with_ids(&t.storage_key)? {
            if let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                cat.storage().maintain_indexes_on_delete(&t.storage_key, &vals, rid)?;
                cat.storage().restore_index_row(&t.storage_key, &vals, rid)?;
            }
        }
    }
    Ok(remaps)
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
    session.with_temp_output_undo(|session| with_dml_txn_inner(engine, session, f))
}

fn with_dml_txn_inner<T, F>(engine: &Engine, session: &mut SessionState, f: F) -> CasResult<T>
where
    F: FnOnce(TxnId, &mut SessionState) -> CasResult<T>,
{
    if let Some(tid) = session.current_txn {
        // RT: atomicidade de statement dentro de BEGIN TRAN (erro desfaz so o statement).
        let mark = engine.txn.lock().unwrap().undo_mark(tid);
        let since = Some(engine.wal.lock().unwrap().next_lsn());
        let savepoint = "\u{1}raft_statement";
        let resets = session.raft_identity_resets.clone();
        if cassql_core::det::is_active() {
            engine.wal.lock().unwrap().append(tid.0, WalRecordType::Savepoint { name: savepoint.into() })?;
        }
        match f(tid, session).and_then(|value| ensure_not_canceled(session).map(|()| value)) {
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
                session.raft_identity_resets = resets;
                let mut cat = engine.catalog.lock().unwrap();
                if let Err(wal_error) = engine.wal.lock().unwrap().ensure_writable() {
                    return Err(if cassql_core::det::is_active() && matches!(e, CasError::Io(_) | CasError::Storage(_)) {
                        e
                    } else {
                        wal_error
                    });
                }
                let entries = engine.txn.lock().unwrap().rollback_since(tid, mark).map_err(deterministic_dml_error)?;
                let ddl = undoes_ddl(&entries);
                apply_undo_entries(engine, tid, &mut cat, entries)?;
                if cassql_core::det::is_active() {
                    cat.storage().commit_flush().map_err(deterministic_dml_error)?;
                } else if ddl {
                    cat.storage().commit_flush()?;
                    cat.flush_ddl()?;
                }
                engine.wal.lock().unwrap().append(tid.0, WalRecordType::RollbackTo { name: savepoint.into(), since })?;
                Err(e)
            }
        }
    } else {
        let tid = begin_session_txn(engine, session, true)?;
        // RT: durante o statement a transacao automatica fica visivel na sessao (ROLLBACK em trigger).
        session.current_txn = Some(tid);
        session.trancount = 1;
        let previous_autocommit = session.temp_state.autocommit_txn.replace(tid);
        let res = f(tid, session).and_then(|value| ensure_not_killed(engine, session).and_then(|()| ensure_not_canceled(session)).map(|()| value));
        session.temp_state.autocommit_txn = previous_autocommit;
        let rolled_back_inside = session.current_txn.is_none();
        session.current_txn = None;
        session.trancount = 0;
        if rolled_back_inside {
            return Err(trigger_ended_batch_abort(session, res.err()));
        }
        match res {
            Ok(val) => {
                if let Err(e) = commit_sql(engine, session, tid) {
                    if change_set::leader().is_some() {
                        session.undo_session_txn();
                        let active = engine.txn.lock().unwrap().state(tid) == Some(cassql_txn::TxnState::Active);
                        if active && !change_set::undecided(&e) { rollback_full_txn(engine, tid)?; }
                        return Err(e);
                    }
                    // O WAL pode ter confirmado antes de uma falha ao liberar reservas Raft.
                    if cassql_core::det::is_active()
                        && engine.txn.lock().unwrap().state(tid) == Some(cassql_txn::TxnState::Committed)
                    {
                        session.temp_state.undo.clear();
                        return Err(deterministic_dml_error(e));
                    }
                    // Com o log falho não há como desfazer: vale o erro do COMMIT.
                    if engine.wal.lock().unwrap().ensure_writable().is_err() {
                        session.undo_session_txn();
                        return Err(deterministic_dml_error(e));
                    }
                    session.undo_session_txn();
                    rollback_full_txn(engine, tid)?;
                    return Err(deterministic_dml_error(e));
                }
                session.temp_state.undo.clear();
                Ok(val)
            }
            Err(err) => {
                session.undo_session_txn();
                // WAL falho ou indeterminado: preservar a falha original e não publicar Abort.
                if engine.wal.lock().unwrap().ensure_writable().is_err() {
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
    view: Option<&ViewTarget>,
    columns: &[String],
    output: Option<&OutputClause>,
    source: &InsertSource,
    out: &mut ExecResult,
) -> CasResult<()> {
    let raw_name = table.name();
    let is_temp = table.parts.len() == 1
        && (raw_name.starts_with('#') || raw_name.starts_with('@'));
    let meta = if is_temp || cassql_core::det::is_active() || matches!(source, InsertSource::Exec(_)) { None } else {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, table);
        cat.get_table_in_db(&db, &schema, &name).cloned()
    };
    let sequence = meta.as_ref().is_some_and(|meta| {
        // O parser representa NEXT VALUE FOR como função; a forma entre aspas é o nome no AST.
        format!("{source:?}{ctes:?}").contains("\"NEXT_VALUE_FOR\"")
            || meta.columns.iter().any(|col| col.default_expr.as_deref().is_some_and(|expr| {
                let sql = expr.to_ascii_uppercase();
                sql.contains("NEXT_VALUE_FOR") || sql.contains("NEXT VALUE FOR")
            }))
    });
    let early = sequence || !is_temp && !cassql_core::det::is_active()
        && (matches!(source, InsertSource::Query(q) if query::query_reserves_rows(q))
            || ctes.iter().any(|cte| query::query_reserves_rows(&cte.query)));
    let execute = |session: &mut SessionState, out: &mut ExecResult| {
        let prepared = meta.as_ref().filter(|_| sequence);
        if let Some(meta) = prepared {
            let tid = session.current_txn.unwrap();
            lock_wait(engine, session, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentExclusive)?;
            check_dml_index_state(engine, meta)?;
            let keys = row_keys(engine, meta);
            let parents = keys.parents.into_iter().map(|(_, parent, _)| parent).collect::<BTreeSet<_>>();
            for parent in parents {
                lock_wait(engine, session, tid, LockResource::Table(parent), LockMode::IntentShared)?;
            }
        }
        exec_insert_rows(engine, session, ctes, table, view, columns, output, source, prepared, out)
    };
    if early && session.current_txn.is_none() {
        with_dml_txn(engine, session, |_, session| execute(session, out))
    } else {
        execute(session, out)
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_insert_rows(
    engine: &Engine, session: &mut SessionState, ctes: &[Cte], table: &ObjectName, view: Option<&ViewTarget>,
    columns: &[String], output: Option<&OutputClause>, source: &InsertSource, meta: Option<&TableMeta>, out: &mut ExecResult,
) -> CasResult<()> {
    let cte_map = eval_dml_ctes(engine, session, ctes)?;

    let mut source_udts = Vec::new();
    let has_clr_types = cassql_catalog::has_clr_types();
    // Collect source rows as Vec<Vec<Option<SqlValue>>> (None means DEFAULT)
    let mut source_rows: Vec<Vec<Option<SqlValue>>> = match source {
        InsertSource::DefaultValues => vec![Vec::new()],
        InsertSource::Values(expr_rows) => {
            let empty_row = RowContext::empty();
            if cassql_catalog::has_clr_types() {
                for row in expr_rows {
                    for (index, expr) in row.iter().enumerate() {
                        if let Some(ty) = eval::udt_expr_type(engine, session, &empty_row, expr)? {
                            source_udts.push((index, ty));
                        }
                    }
                }
            }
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
            if has_clr_types {
                source_udts.extend(rs.columns.into_iter().enumerate().filter_map(|(index, column)| match column.sql_type {
                    SqlType::ClrUdt(ty) => Some((index, *ty)),
                    _ => None,
                }));
            }
            rs.rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect()
        }
        InsertSource::Exec(exec_stmt) => {
            let mut sub_out = ExecResult::default();
            let results = session.results;
            procedural::exec_single_statement(
                engine,
                session,
                &Statement::Exec(exec_stmt.clone()),
                None,
                &mut sub_out,
            )?;
            session.results = results; // só as linhas do primeiro resultado ficam
            let rs = sub_out.result_sets.into_iter().next().unwrap_or_default();
            rs.rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect()
        }
    };

    if table.parts.len() == 1 && table.name().starts_with(['#', '@']) {
        let raw_name = table.name();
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
        for (index, source) in &source_udts { check_insert_clr_assignment(session, &meta, columns, *index, source)?; }
        let preconverted = batch_insert_udt(engine, session, &meta, columns, &mut source_rows)?;
        let checks = temp_check_meta(&meta);
        // RT2: PK/UNIQUE/CHECK/NOT NULL em #temp e @tabela; o statement e atomico (erro desfaz as linhas ja postas).
        let orig_len = session.temp_tables.get(&tkey).map(|(_, r)| r.len()).unwrap_or(0);
        for src_row in source_rows {
            let step = (|| -> CasResult<Vec<SqlValue>> {
                let built = build_row_for_insert(engine, session, &meta, columns, &src_row, true, preconverted)?;
                if let Some(checks) = &checks {
                    validate_temp_row(engine, session, checks, &[], &built)?;
                }
                let existing = &session.temp_tables[&tkey].1;
                for c in meta.constraints.iter().filter(|c| !c.is_disabled) {
                    if let ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } = &c.kind {
                        validate_temp_row_key(session.collation, &meta, existing, &built, c, columns)?;
                    }
                }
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
            session.remember_temp_table(&tkey);
            if let Some((_, rows_vec)) = session.temp_tables.get_mut(&tkey) {
                rows_vec.push(built.clone());
            }
            inserted_rows.push(built);
        }
        let cnt = inserted_rows.len();
        if let Some(oc) = output {
            if let Err(error) = emit_output_clause(engine, session, oc, &meta, &inserted_rows, &[], out) {
                session.temp_tables.get_mut(&tkey).unwrap().1.truncate(orig_len);
                return Err(error);
            }
        }
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) inserted.", cnt);
        return Ok(());
    }

    let current;
    let meta = if let Some(meta) = meta { meta } else {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, table);
        current = cat.get_table_in_db(&db, &schema, &name).cloned().ok_or_else(|| CasError::Sql {
            number: 208, message: format!("Invalid object name '{}'.", table.full_name()),
        })?;
        &current
    };
    check_clustered_access(meta)?;
    for (index, source) in &source_udts { check_insert_clr_assignment(session, meta, columns, *index, source)?; }
    let preconverted = batch_insert_udt(engine, session, meta, columns, &mut source_rows)?;

    // RT: INSTEAD OF INSERT substitui a operacao (nada e gravado na tabela).
    if has_triggers(engine, meta, CatTriggerEvent::Insert, CatTriggerTiming::InsteadOf) {
        let mut rows = Vec::with_capacity(source_rows.len());
        for src_row in &source_rows {
            rows.push(build_row_for_insert(engine, session, meta, columns, src_row, false, preconverted)?);
        }
        let cnt = rows.len();
        with_dml_txn(engine, session, |tid, sess| {
            lock_wait(engine, sess, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentExclusive)?;
            check_dml_index_state(engine, meta)?;
            fire_triggers(
                engine,
                sess,
                meta,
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
        lock_wait(
            engine,
            sess,
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive },
        )?;
        check_dml_index_state(engine, meta)?;
        let keys = row_keys(engine, meta);

        let mut inserted = Vec::with_capacity(source_rows.len());
        for src_row in &source_rows {
            ensure_not_interrupted(engine, sess)?;
            let mut built = build_row_for_insert(engine, sess, meta, columns, src_row, false, preconverted)?;
            lock_row_keys(engine, sess, tid, &keys, None, Some(&built))?;
            validate_row_constraints(engine, sess, meta, &built, None)?;
            insert_indexed_row(engine, tid, &meta.storage_key, &mut built)?;
            inserted.push(built);
        }
        // RT: OUTPUT e triggers AFTER rodam dentro da transacao do statement (ROLLBACK no trigger desfaz o INSERT).
        if let Some(oc) = output {
            emit_dml_output(engine, sess, oc, meta, view, &inserted, &[], out)?;
        }
        if !inserted.is_empty() {
            fire_triggers(
                engine,
                sess,
                meta,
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

fn check_insert_clr_assignment(session: &SessionState, meta: &TableMeta, names: &[String], index: usize,
    source: &cassql_types::ClrUdtType) -> CasResult<()> {
    let target = if names.is_empty() {
        let identity = session.identity_insert_table.as_deref().is_some_and(|name|
            name.eq_ignore_ascii_case(&meta.name) || name.eq_ignore_ascii_case(&format!("{}.{}", meta.schema, meta.name)));
        meta.columns.iter().filter(|c| c.computed_expr.is_none() && (!c.is_identity || identity)
            && meta.ledger_generated(&c.name).is_none() && !meta.ledger_column_dropped(&c.name)).nth(index)
    } else {
        names.get(index).and_then(|name| meta.columns.iter().find(|col| col.name.eq_ignore_ascii_case(name)))
    };
    if let Some(col) = target {
        eval::check_clr_assignment(source, &col.type_name, col.clr_type.as_ref(), true)?;
    }
    Ok(())
}

fn batch_insert_udt(engine: &Engine, session: &SessionState, meta: &TableMeta, names: &[String],
    rows: &mut [Vec<Option<SqlValue>>]) -> CasResult<bool> {
    if rows.len() < 2 || !meta.columns.iter().any(|col| col.clr_type.is_some()) { return Ok(false); }
    let explicit_identity = session.identity_insert_table.as_deref().is_some_and(|name|
        name.eq_ignore_ascii_case(&meta.name) || name.eq_ignore_ascii_case(&format!("{}.{}", meta.schema, meta.name)));
    let targets: Vec<_> = if names.is_empty() {
        meta.columns.iter().filter(|c| c.computed_expr.is_none() && (!c.is_identity || explicit_identity)
            && meta.ledger_generated(&c.name).is_none() && !meta.ledger_column_dropped(&c.name)).map(Some).collect()
    } else {
        names.iter().map(|name| meta.columns.iter().find(|col| col.name.eq_ignore_ascii_case(name))).collect()
    };
    if rows.iter().any(|row| row.len() != targets.len()) { return Ok(false); }
    for (index, column) in targets.into_iter().enumerate() {
        let Some(ty) = column.and_then(|col| col.clr_type.as_ref()) else { continue };
        let mut values: Vec<_> = rows.iter_mut().filter_map(|row| row[index].as_mut())
            .map(|value| std::mem::replace(value, SqlValue::Null)).collect();
        clr::coerce_udt_rows(engine, session, ty, &mut values)?;
        for (slot, value) in rows.iter_mut().filter_map(|row| row[index].as_mut()).zip(values) { *slot = value; }
    }
    Ok(true)
}

/// Último IDENTITY da tabela e se já houve algum. No líder Raft conta também o que o log ainda não confirmou.
pub(crate) fn identity_state(cat: &cassql_catalog::CatalogManager, session: &SessionState, table: &TableMeta) -> Option<(i64, bool)> {
    let column = table.columns.iter().find(|column| column.is_identity)?;
    let confirmed = (column.identity_current, column.identity_has_generated);
    if !cassql_core::det::captures_raft_v4_counters() { return Some(confirmed); }
    let Ok((key, _, _)) = cat.raft_identity_key(&table.database, &table.schema, &table.name) else { return Some(confirmed); };
    Some(session.raft_identity_resets.get(&key).copied().or_else(|| cat.pending_raft_counter(key)).unwrap_or(confirmed))
}

fn build_row_for_insert(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    col_list: &[String],
    src_vals: &[Option<SqlValue>],
    temporary: bool,
    preconverted: bool,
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
                    && meta.ledger_generated(&c.name).is_none() && !meta.ledger_column_dropped(&c.name)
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
            ledger::writable_column(meta, cname)?;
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
        if col.computed_expr.is_some() || meta.ledger_generated(&col.name).is_some() || meta.ledger_column_dropped(&col.name) {
            continue;
        }
        if fills_rowversion(col) {
            if matches!(&mapped[idx], Some(Some(v)) if !v.is_null()) {
                return Err(CasError::Sql { number: 273, message: "Cannot insert an explicit value into a timestamp column. Use INSERT with a column list to exclude the timestamp column, or insert a DEFAULT into the timestamp column.".into() });
            }
            row[idx] = next_rowversion();
            continue;
        }
        let target_ty = parse_sql_type_str(&col.type_name);
        let raw_val = match &mapped[idx] {
            Some(Some(v)) => {
                if col.is_identity {
                    if let Ok(n) = implicit_convert(v, &target_ty).and_then(|value| value.to_i64()) {
                        // RT: IDENTITY_INSERT com valor alem do contador avanca o seed (evita PK duplicada).
                        if temporary {
                            session.temp_identity(meta, col, Some(n))?;
                        } else {
                            let mut cat = engine.catalog.lock().unwrap();
                            let inc = col.identity_increment;
                            let cur = cat.get_table_in_db(&meta.database, &meta.schema, &meta.name).and_then(|table| identity_state(&cat, session, table));
                            if let Some((current, generated)) = cur {
                                let beyond = !generated
                                    || (inc > 0 && n > current)
                                    || (inc < 0 && n < current);
                                if beyond {
                                    // Depois de TRUNCATE na mesma transação, é o reinício que vai ao log no COMMIT.
                                    let reset = if session.raft_identity_resets.is_empty() { None } else {
                                        let (key, _, _) = cat.raft_identity_key(&meta.database, &meta.schema, &meta.name)?;
                                        session.raft_identity_resets.get_mut(&key)
                                    };
                                    match reset {
                                        Some(state) => *state = (n, true),
                                        None => cat.raise_identity(&meta.database, &meta.schema, &meta.name, n)?,
                                    }
                                }
                            }
                        }
                        session.last_identity = Some(SqlValue::I64(n));
                        session.scope_identity = Some(SqlValue::I64(n));
                    }
                }
                v.clone()
            }
            Some(None) | None => {
                if col.is_identity {
                    let next_id = if temporary {
                        session.temp_identity(meta, col, None)?
                    } else {
                        let mut cat = engine.catalog.lock().unwrap();
                        let reset = if session.raft_identity_resets.is_empty() { None } else {
                            let (key, seed, increment) = cat.raft_identity_key(&meta.database, &meta.schema, &meta.name)?;
                            session.raft_identity_resets.get_mut(&key).map(|state| (state, seed, increment))
                        };
                        if let Some((state, seed, increment)) = reset {
                            let value = if state.1 { state.0.checked_add(increment).ok_or_else(|| CasError::Sql {
                                number: 8115, message: "Estouro na geração de IDENTITY após TRUNCATE.".into(),
                            })? } else { seed };
                            *state = (value, true);
                            value
                        } else { cat.next_identity_in_db(&meta.database, &meta.schema, &meta.name)? }
                    };
                    let id_val = SqlValue::I64(next_id);
                    session.last_identity = Some(id_val.clone());
                    session.scope_identity = Some(id_val.clone());
                    id_val
                } else if let Some(ref def_sql) = col.default_expr {
                    eval_default(engine, session, meta, def_sql, &empty_row)?
                } else {
                    SqlValue::Null
                }
            }
        };

        let coerced = if let Some(ty) = &col.clr_type {
            if preconverted && matches!(mapped[idx], Some(Some(_))) { raw_val }
            else { clr::coerce_udt(engine, session, ty, raw_val)? }
        } else if raw_val.is_null() {
            SqlValue::Null
        } else {
            check_truncation(meta, col, &raw_val, &target_ty)?;
            let raw_val = eval::check_native_type(&col.type_name, raw_val)?; // P3: json / vector(n)
            column_convert(col, &raw_val, &target_ty)?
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
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        })
        .collect();
    for (idx, col) in meta.columns.iter().enumerate() {
        if let Some(ref csql) = col.computed_expr {
            let rctx = RowContext {
                columns: bindings.clone(),
                values: row.clone(),
                outer: None,
            };
            let v = sec::in_table_db(session, meta, |s| eval_sql_scalar_expr(engine, s, csql, &rctx))?;
            row[idx] = ledger::computed_value(col, v)?;
        }
    }

    let _ = empty_ctes;
    Ok(row)
}

/// Coluna `rowversion` que o motor preenche. No cluster continua como era: o valor sairia diferente em cada nó.
fn fills_rowversion(col: &ColumnMeta) -> bool {
    let ty = col.type_name.trim();
    (ty.eq_ignore_ascii_case("rowversion") || ty.eq_ignore_ascii_case("timestamp")) && !cassql_core::det::is_active()
}

/// Valor de `rowversion` maior que todos os anteriores: o relógio em microssegundos, e nunca o mesmo duas vezes.
/// ponytail: não grava contador; se o relógio do servidor for atrasado entre duas aberturas, os valores novos podem ser
/// menores que os antigos. Guardar o último por banco, como o SQL Server, se isso ou o `@@DBTS` fizer falta.
fn next_rowversion() -> SqlValue {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = Utc::now().timestamp_micros().max(1) as u64;
    let last = LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| Some(now.max(last + 1))).unwrap_or_default();
    SqlValue::Bytes(now.max(last + 1).to_be_bytes().to_vec())
}

fn stamp_rowversion(meta: &TableMeta, row: &mut [SqlValue]) {
    for (value, _) in row.iter_mut().zip(&meta.columns).filter(|(_, col)| fills_rowversion(col)) { *value = next_rowversion(); }
}

fn column_convert(col: &ColumnMeta, val: &SqlValue, ty: &SqlType) -> CasResult<SqlValue> {
    cassql_types::convert::convert_collated(val, ty, None, Collation::uses_utf8(&col.collation))
}

/// RT: erro 2628 quando o valor excede o tamanho declarado da coluna (char/varchar/nchar/nvarchar/binary).
fn check_truncation(
    meta: &TableMeta,
    col: &ColumnMeta,
    val: &SqlValue,
    ty: &SqlType,
) -> CasResult<()> {
    let trunc = match (ty, val) {
        (SqlType::VarChar { max: Some(m) }, SqlValue::String(s))
        | (SqlType::NVarChar { max: Some(m) }, SqlValue::String(s))
        | (SqlType::Char { len: m }, SqlValue::String(s))
        | (SqlType::NChar { len: m }, SqlValue::String(s)) if s.len() > *m => {
            let unicode = matches!(ty, SqlType::NVarChar { .. } | SqlType::NChar { .. });
            let utf8 = !unicode && Collation::uses_utf8(&col.collation)
                && !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2());
            let mut restante = *m;
            let Some((fim, _)) = s.char_indices().find(|&(_, c)| {
                let largura = if unicode { c.len_utf16() } else if utf8 { c.len_utf8() } else { 1 };
                if largura > restante {
                    return true;
                }
                restante -= largura;
                false
            }) else {
                return Ok(());
            };
            format!(" Truncated value: '{}'.", &s[..fim])
        }
        (SqlType::VarBinary { max: Some(m) } | SqlType::Binary { len: m }, SqlValue::Bytes(b)) if b.len() > *m => String::new(),
        _ => return Ok(()),
    };
    Err(CasError::Sql {
        number: 2628,
        message: format!(
            "String or binary data would be truncated in table '{}.{}.{}', column '{}'.{}",
            meta.database, meta.schema, meta.name, col.name, trunc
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

/// DEFAULT de uma linha: funções e sequências são as do banco da tabela, mas `DB_NAME()`, `USER_NAME()` e `OBJECT_ID()` respondem
/// pela sessão (medido no SQL Server 2025).
fn eval_default(engine: &Engine, session: &mut SessionState, meta: &TableMeta, expr_sql: &str, row: &RowContext<'_>) -> CasResult<SqlValue> {
    session.names_db = sec::foreign_table_db(session, meta).map(str::to_string);
    let value = eval_sql_scalar_expr(engine, session, expr_sql, row);
    session.names_db = None;
    value
}

fn check_clr_defaults(engine: &Engine, session: &mut SessionState, db: &str, columns: &[ColumnMeta]) -> CasResult<()> {
    if !cassql_catalog::has_clr_types() { return Ok(()); }
    let previous = session.names_db.replace(db.to_owned());
    let result = columns.iter().try_for_each(|column| {
        let Some(sql) = &column.default_expr else { return Ok(()) };
        let Some(expr) = parse_scalar_cached(engine, sql)? else { return Ok(()) };
        if let Some(source) = eval::udt_expr_type(engine, session, &RowContext::empty(), &expr)? {
            eval::check_clr_assignment(&source, &column.type_name, column.clr_type.as_ref(), true)?;
        }
        Ok(())
    });
    session.names_db = previous;
    result
}

/// RT2: NOT NULL / PK / UNIQUE / CHECK para #temp e variaveis de tabela (FK nao existe em temp).
fn validate_temp_row(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    existing: &[Vec<SqlValue>],
    row: &[SqlValue],
) -> CasResult<()> {
    for (i, col) in meta.columns.iter().enumerate() {
        if !col.nullable && row.get(i).is_none_or(SqlValue::is_null) {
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
        .map(|c| ColumnBinding { table_alias: Some(meta.name.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
        .collect();
    for c in &meta.constraints {
        if c.is_disabled {
            continue;
        }
        match &c.kind {
            ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => {
                validate_temp_row_key(session.collation, meta, existing, row, c, columns)?;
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

fn validate_temp_row_key(collation: Collation, meta: &TableMeta, existing: &[Vec<SqlValue>], row: &[SqlValue],
    c: &ConstraintMeta, columns: &[String]) -> CasResult<()> {
    let is_pk = matches!(c.kind, ConstraintKind::PrimaryKey { .. });
    let idxs = positions(meta, columns);
    let tuple: Vec<_> = idxs.iter().map(|&i| row.get(i).unwrap_or(&SqlValue::Null)).collect();
    if is_pk && tuple.iter().any(|v| v.is_null()) {
        return alter_error(515, format!("Cannot insert NULL into PRIMARY KEY constraint '{}'.", c.name));
    }
    if existing.iter().any(|ev| idxs.iter().zip(&tuple).all(|(&ci, nv)| {
        sql_value_eq_for_grouping(ev.get(ci).unwrap_or(&SqlValue::Null), nv, collation)
    })) {
        let values = tuple.iter().map(|v| if v.is_null() { "<NULL>".to_string() } else { v.to_string_repr() })
            .collect::<Vec<_>>().join(", ");
        return alter_error(2627, format!(
            "Violation of {} constraint '{}'. Cannot insert duplicate key in object '{}'. The duplicate key value is ({}).",
            if is_pk { "PRIMARY KEY" } else { "UNIQUE KEY" }, c.name, meta.name, values));
    }
    Ok(())
}

/// Validates NOT NULL, PRIMARY KEY, UNIQUE, CHECK, and outgoing FOREIGN KEY constraints for a row.
/// `replaces`: posição e valores anteriores da linha alterada. FK cujas colunas não mudaram não é conferida de novo.
fn validate_row_constraints(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    row: &[SqlValue],
    replaces: Option<(RowId, &[SqlValue])>,
) -> CasResult<()> {
    let collation = session.collation;
    let ignore_rid = replaces.map(|(rid, _)| rid);

    // 1. NOT NULL checks
    for (i, col) in meta.columns.iter().enumerate() {
        // Colunas geradas pelo Ledger só são preenchidas depois, em `ledger::prepare_insert`.
        if !col.nullable && row.get(i).map(|v| v.is_null()).unwrap_or(true)
            && meta.ledger_generated(&col.name).is_none() && !meta.ledger_column_dropped(&col.name)
        {
            return Err(CasError::Sql {
                number: 515,
                message: format!(
                    "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls.",
                    col.name, meta.schema, meta.name
                ),
            });
        }
    }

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
                // UPDATE que não muda a chave não a confere de novo. NULL conta como mudança: é o que as ações da FK passam aqui.
                if replaces.is_some_and(|(_, old)| col_idxs.iter().all(|&i| old.get(i).is_some_and(|v| !v.is_null()))
                    && perf_key_bytes(old, &col_idxs, collation) == perf_key_bytes(row, &col_idxs, collation))
                {
                    continue;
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
            ConstraintKind::ForeignKey { columns, .. }
                if replaces.is_some_and(|(_, old)| positions(meta, columns).into_iter().all(|i| old.get(i) == row.get(i))) => {}
            ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. } => {
                check_row_constraint(engine, session, meta, row, c, None)?;
            }
            ConstraintKind::Default { .. } => {}
        }
    }

    let indexes = independent_unique_indexes(&engine.catalog.lock().unwrap(), meta);
    for index in indexes {
        if !index.filter.includes(row) { continue; }
        let cols = &index.storage.column_indices;
        let collations = index_collations(meta, cols);
        let values = cols.iter().map(|&i| row.get(i).cloned().unwrap_or(SqlValue::Null)).collect::<Vec<_>>();
        let comparable = (Collation::default(), collations.as_slice());
        if replaces.is_some_and(|(_, previous)| index.filter.includes(previous) && perf_key_bytes_collated(previous, cols, collation, &collations)
            == index_key_bytes(&values, collation, &collations)) {
            continue;
        }
        if perf_key_exists_collated(engine, &meta.storage_key, cols, comparable, &values, false, ignore_rid, &index.filter)? {
            let name = index.storage.name.rsplit_once("::").map_or(index.storage.name.as_str(), |(_, name)| name);
            return Err(CasError::Sql { number: 2601, message: format!(
                "Cannot insert duplicate key row in object '{}.{}' with unique index '{name}'.", meta.schema, meta.name) });
        }
    }
    Ok(())
}

/// O CHECK já lido sobre uma linha: 547 quando dá falso; NULL passa.
fn check_row_expr(engine: &Engine, session: &mut SessionState, meta: &TableMeta, constraint: &ConstraintMeta, expr: &Expr, row: &RowContext<'_>) -> CasResult<()> {
    if sec::in_table_db(session, meta, |s| eval_predicate(engine, s, expr, row, &CteMap::new(), None))? == SqlBool::False {
        return alter_error(547, format!(
            "The statement conflicted with the CHECK constraint \"{}\". The conflict occurred in table \"{}.{}\".",
            constraint.name, meta.schema, meta.name));
    }
    Ok(())
}

fn check_row_constraint(
    engine: &Engine, session: &mut SessionState, meta: &TableMeta, row: &[SqlValue],
    constraint: &ConstraintMeta, confirmed_parent: Option<&HashSet<Vec<u8>>>,
) -> CasResult<()> {
    match &constraint.kind {
        ConstraintKind::Check { expr_sql } => {
            if let Some(expr) = parse_scalar_cached(engine, expr_sql)? {
                let rctx = RowContext {
                    columns: meta.columns.iter().map(|c| ColumnBinding {
                        table_alias: Some(meta.name.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
                    }).collect(),
                    values: row.to_vec(), outer: None,
                };
                check_row_expr(engine, session, meta, constraint, &expr, &rctx)?;
            }
        }
        ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } => {
            let values: Vec<_> = columns.iter().map(|name| meta.columns.iter()
                .position(|c| c.name.eq_ignore_ascii_case(name)).and_then(|i| row.get(i))
                .cloned().unwrap_or(SqlValue::Null)).collect();
            if values.iter().any(SqlValue::is_null) {
                return Ok(());
            }
            // PERF: só a chave do pai sai do catálogo; copiar a definição dele a cada linha dominava a conferência da FK.
            let (parent_key, indexes) = {
                let cat;
                let parent = if ref_schema.eq_ignore_ascii_case(&meta.schema) && ref_table.eq_ignore_ascii_case(&meta.name) {
                    meta
                } else {
                    cat = engine.catalog.lock().unwrap();
                    cat.get_table_in_db(&meta.database, ref_schema, ref_table)
                        .filter(|table| !table.internal && table.queue.is_none())
                        .ok_or_else(|| CasError::Sql { number: 547, message: format!(
                            "FOREIGN KEY '{}' references missing table '{}.{}'.", constraint.name, ref_schema, ref_table) })?
                };
                check_udt_fk(&meta.name, &meta.columns, columns, &parent.name, &parent.columns, ref_columns)?;
                let indexes: Vec<_> = if ref_columns.is_empty() {
                    parent.columns.iter().enumerate().filter_map(|(i, c)| c.is_pk.then_some(i)).collect()
                } else { positions(parent, ref_columns) };
                (parent.storage_key.clone(), indexes)
            };
            if cassql_core::det::is_raft_sql_v3() && parent_key != meta.storage_key {
                if let Some(tid) = session.current_txn {
                    lock_wait(engine, session, tid, LockResource::Table(parent_key.clone()), LockMode::Shared)?;
                }
            }
            let n = indexes.len().min(values.len());
            let (indexes, values) = (&indexes[..n], &values[..n]);
            let found = if let Some(keys) = confirmed_parent {
                keys.contains(&sql_value_group_key(values, session.collation))
            } else {
                perf_key_exists(engine, &parent_key, indexes, session.collation, values, false, None)?
            };
            if !found {
                return alter_error(547, format!(
                    "The INSERT or UPDATE statement conflicted with the FOREIGN KEY constraint \"{}\". The conflict occurred in table \"{}.{}\".",
                    constraint.name, ref_schema, ref_table));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Colunas cujos valores a gravação de uma linha disputa com outras transações.
#[derive(Default)]
struct RowKeys {
    table: String,
    /// PRIMARY KEY, UNIQUE, índice único e colunas referenciadas por FK de outra tabela.
    own: Vec<Vec<usize>>,
    indexes: Vec<(Vec<usize>, Vec<Collation>, IndexFilter)>,
    /// FKs da tabela: (colunas, tabela pai, colunas do pai).
    parents: Vec<(Vec<usize>, String, Vec<usize>)>,
}

fn positions(table: &TableMeta, names: &[String]) -> Vec<usize> {
    names.iter().filter_map(|name| table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))).collect()
}

fn index_collations(table: &TableMeta, columns: &[usize]) -> Vec<Collation> {
    columns.iter().map(|&i| {
        let name = &table.columns[i].collation;
        Collation::from_name(name).unwrap_or_else(|| {
            let name = name.to_ascii_uppercase();
            if name.ends_with("_BIN") || name.ends_with("_BIN2") || name.contains("_BIN_") || name.contains("_BIN2_") { Collation::Latin1GeneralBin2 }
            else if name.contains("_CS_") { Collation::SqlLatin1GeneralCp1CsAs }
            else if name.contains("_CI_AI") { Collation::SqlLatin1GeneralCp1CiAi }
            else { Collation::default() }
        })
    }).collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct IndexFilter(Vec<(usize, FilterPredicate)>);

#[derive(Clone, Debug, PartialEq)]
enum FilterPredicate {
    Null(bool),
    Compare(BinOp, SqlValue, Collation),
    In(Vec<SqlValue>, Collation),
}

impl IndexFilter {
    fn compile(table: &TableMeta, expr: &Expr) -> CasResult<Self> {
        let invalid = || CasError::Sql { number: 10735, message: "Invalid filter predicate for a filtered index.".into() };
        let column = |expr: &Expr| {
            let Expr::Identifier(name) = expr else { return None };
            table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
        };
        let literal = |index: usize, expr: &Expr| {
            let value = match expr {
                Expr::Literal(v) => v.to_sql_value(),
                Expr::Unary { op: UnaryOp::Minus | UnaryOp::Plus, expr: inner } => {
                    let Expr::Literal(v) = inner.as_ref() else { return Err(invalid()) };
                    if matches!(expr, Expr::Unary { op: UnaryOp::Minus, .. }) {
                        let text = format!("-{}", v.to_sql_value().to_string_repr());
                        if !matches!(v, Literal::Int(_) | Literal::Float(_) | Literal::Decimal(_)) { return Err(invalid()); }
                        SqlValue::String(text)
                    } else { v.to_sql_value() }
                }
                _ => return Err(invalid()),
            };
            implicit_convert(&value, &parse_sql_type_str(&table.columns[index].type_name)).map_err(|_| invalid())
        };
        let mut stack = vec![expr];
        let mut terms = Vec::new();
        while let Some(expr) = stack.pop() {
            match expr {
                Expr::Binary { left, op: BinOp::And, right } => { stack.push(right); stack.push(left); }
                Expr::IsNull { expr, negated } => terms.push((column(expr).ok_or_else(invalid)?, FilterPredicate::Null(*negated))),
                Expr::InList { expr, list, negated: false } => {
                    let i = column(expr).ok_or_else(invalid)?;
                    let values = list.iter().map(|v| literal(i, v)).collect::<CasResult<_>>()?;
                    terms.push((i, FilterPredicate::In(values, index_collations(table, &[i])[0])));
                }
                Expr::Binary { left, op: op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), right } => {
                    let (i, op, value) = if let Some(i) = column(left) { (i, *op, right) } else {
                        let i = column(right).ok_or_else(invalid)?;
                        let op = match op { BinOp::Lt => BinOp::Gt, BinOp::Le => BinOp::Ge, BinOp::Gt => BinOp::Lt, BinOp::Ge => BinOp::Le, op => *op };
                        (i, op, left)
                    };
                    terms.push((i, FilterPredicate::Compare(op, literal(i, value)?, index_collations(table, &[i])[0])));
                }
                _ => return Err(invalid()),
            }
        }
        Ok(Self(terms))
    }

    fn includes(&self, row: &[SqlValue]) -> bool {
        self.0.iter().all(|(i, predicate)| {
            let value = row.get(*i).unwrap_or(&SqlValue::Null);
            match predicate {
                FilterPredicate::Null(negated) => value.is_null() != *negated,
                FilterPredicate::In(values, collation) => !value.is_null() && values.iter().any(|other|
                    !other.is_null() && eval::sql_value_eq_for_grouping(value, other, *collation)),
                FilterPredicate::Compare(op, other, collation) => {
                    if value.is_null() || other.is_null() { return false; }
                    let Ok(Some(ord)) = cassql_types::collation::sql_cmp(value, other, *collation) else { return false };
                    match op {
                        BinOp::Eq => ord.is_eq(), BinOp::Ne => ord.is_ne(), BinOp::Lt => ord.is_lt(),
                        BinOp::Le => ord.is_le(), BinOp::Gt => ord.is_gt(), BinOp::Ge => ord.is_ge(),
                        _ => unreachable!("operador de filtro não validado"),
                    }
                }
            }
        })
    }
}

struct UniqueIndex {
    storage: StorageIndexMeta,
    filter: IndexFilter,
    filtered: bool,
}

fn independent_unique_indexes(cat: &CatalogManager, table: &TableMeta) -> Vec<UniqueIndex> {
    let current = cat.find_table_by_storage_key(&table.storage_key).unwrap_or(table);
    let mut indexes: Vec<_> = cat.storage_ref().list_table_indexes(&current.storage_key).into_iter().filter_map(|index| {
        let meta = current.indexes.iter().find(|i| index.name == format!("{}::{}", current.storage_key, i.name));
        if !meta.map_or_else(|| index.is_unique(), |i| i.is_unique && !i.is_disabled && !i.is_primary_key && !i.is_unique_constraint) {
            return None;
        }
        let predicate = meta.and_then(|i| i.filter_expr.as_deref());
        let filter = meta.map(|meta| index_filter(current, meta).unwrap_or_else(|_| {
            tracing::warn!(index = %index.name, "Filtro legado de índice único não reconhecido; unicidade aplicada a todas as linhas");
            IndexFilter::default()
        })).unwrap_or_default();
        Some(UniqueIndex { storage: index, filter, filtered: predicate.is_some() })
    }).collect();
    indexes.sort_by(|a, b| a.storage.name.cmp(&b.storage.name));
    indexes
}

/// Colunas da FK na filha e as correspondentes no pai (a PRIMARY KEY, se a FK não disser quais).
fn fk_columns(child: &TableMeta, columns: &[String], parent: &TableMeta, ref_columns: &[String]) -> (Vec<usize>, Vec<usize>) {
    let mut cols = positions(child, columns);
    let mut parent_cols = if ref_columns.is_empty() {
        (0..parent.columns.len()).filter(|&i| parent.columns[i].is_pk).collect()
    } else {
        positions(parent, ref_columns)
    };
    let n = cols.len().min(parent_cols.len());
    cols.truncate(n);
    parent_cols.truncate(n);
    (cols, parent_cols)
}

fn check_udt_fk(child: &str, child_cols: &[ColumnMeta], columns: &[String], parent: &str, parent_cols: &[ColumnMeta], ref_columns: &[String]) -> CasResult<()> {
    if !child_cols.iter().chain(parent_cols).any(|col| col.clr_type.is_some()) { return Ok(()); }
    let parents: Vec<_> = if ref_columns.is_empty() { parent_cols.iter().filter(|col| col.is_pk).collect() }
        else { ref_columns.iter().filter_map(|name| parent_cols.iter().find(|col| col.name.eq_ignore_ascii_case(name))).collect() };
    for (name, right) in columns.iter().zip(parents) {
        let Some(left) = child_cols.iter().find(|col| col.name.eq_ignore_ascii_case(name)) else { continue };
        if left.clr_type != right.clr_type {
            return Err(CasError::Sql { number: 1778, message: format!("Tipos incompatíveis na chave estrangeira: '{child}.{}' e '{parent}.{}'.", left.name, right.name) });
        }
        check_udt_key(parent, right)?;
    }
    Ok(())
}

/// Uma vez por comando. No Raft fica vazio: lá as tabelas inteiras já estão travadas, e nada espera.
fn row_keys(engine: &Engine, meta: &TableMeta) -> RowKeys {
    let mut keys = RowKeys { table: meta.storage_key.clone(), ..Default::default() };
    if cassql_core::det::is_active() {
        if cassql_core::det::is_raft_sql_v3() {
            let cat = engine.catalog.lock().unwrap();
            for constraint in &meta.constraints {
                let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } = &constraint.kind else { continue; };
                if let Some(parent) = cat.get_table_in_db(&meta.database, ref_schema, ref_table) {
                    let (columns, parent_columns) = fk_columns(meta, columns, parent, ref_columns);
                    keys.parents.push((columns, parent.storage_key.clone(), parent_columns));
                }
            }
        }
        return keys;
    }
    let cat = engine.catalog.lock().unwrap();
    for c in meta.constraints.iter().filter(|c| !c.is_disabled) {
        if let ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } = &c.kind {
            keys.own.push(positions(meta, columns));
        }
    }
    keys.indexes.extend(independent_unique_indexes(&cat, meta).into_iter().map(|i| {
        let collations = index_collations(meta, &i.storage.column_indices);
        (i.storage.column_indices, collations, i.filter)
    }));
    keys.indexes.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
    keys.indexes.dedup();
    for table in cat.tables_in_db(&meta.database) {
        for c in table.constraints.iter().filter(|c| !c.is_disabled) {
            let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } = &c.kind else { continue };
            let incoming = ref_schema.eq_ignore_ascii_case(&meta.schema) && ref_table.eq_ignore_ascii_case(&meta.name);
            let outgoing = table.storage_key == meta.storage_key;
            if !incoming && !outgoing {
                continue;
            }
            let Some(parent) = cat.get_table_in_db(&meta.database, ref_schema, ref_table) else { continue };
            let (cols, parent_cols) = fk_columns(table, columns, parent, ref_columns);
            if incoming {
                keys.own.push(parent_cols.clone());
            }
            if outgoing {
                keys.parents.push((cols, parent.storage_key.clone(), parent_cols));
            }
        }
    }
    keys.own.sort();
    keys.own.dedup();
    keys
}

/// Trava as chaves que a linha ganha ou perde, antes de conferir PRIMARY KEY, UNIQUE e FK: quem já mexeu nelas termina
/// primeiro, e a conferência só encontra linhas confirmadas ou da própria transação. A chave do pai fica compartilhada,
/// também quando a filha sai (pode voltar num ROLLBACK), e por isso não é excluída nem alterada até o fim da transação.
fn lock_row_keys(
    engine: &Engine,
    session: &SessionState,
    tid: TxnId,
    keys: &RowKeys,
    old: Option<&[SqlValue]>,
    new: Option<&[SqlValue]>,
) -> CasResult<()> {
    let value = |row: &[SqlValue], i: usize| row.get(i).cloned().unwrap_or(SqlValue::Null);
    let changed = |cols: &[usize]| match (old, new) {
        (Some(old), Some(new)) => cols.iter().any(|&i| value(old, i) != value(new, i)),
        _ => true,
    };
    for cols in keys.own.iter().filter(|cols| changed(cols)) {
        for row in [old, new].into_iter().flatten() {
            lock_wait(engine, session, tid, key_lock_resource(&keys.table, cols, row, cols, session.collation, &[]), LockMode::Exclusive)?;
        }
    }
    for (cols, collations, filter) in &keys.indexes {
        let before = old.filter(|row| filter.includes(row));
        let after = new.filter(|row| filter.includes(row));
        if before.is_some() == after.is_some() && !changed(cols) { continue; }
        for row in [before, after].into_iter().flatten() {
            lock_wait(engine, session, tid, key_lock_resource(&keys.table, cols, row, cols, session.collation, collations), LockMode::Exclusive)?;
        }
    }
    for (cols, parent, parent_cols) in keys.parents.iter().filter(|(cols, _, _)| changed(cols)) {
        for row in [old, new].into_iter().flatten() {
            if cols.iter().any(|&i| value(row, i).is_null()) {
                continue;
            }
            if cassql_core::det::is_raft_sql_v3() {
                lock_wait(engine, session, tid, LockResource::Table(parent.clone()), LockMode::Shared)?;
            } else {
                lock_wait(engine, session, tid, LockResource::Table(parent.clone()), LockMode::IntentShared)?;
                lock_wait(engine, session, tid, key_lock_resource(parent, parent_cols, row, cols, session.collation, &[]), LockMode::Shared)?;
            }
        }
    }
    Ok(())
}

fn key_lock_resource(table: &str, table_cols: &[usize], row: &[SqlValue], cols: &[usize], collation: Collation, column_collations: &[Collation]) -> LockResource {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    (table_cols, perf_key_bytes_collated(row, cols, collation, column_collations)).hash(&mut hash);
    LockResource::Key(table.to_string(), hash.finish())
}

fn insert_indexed_row(engine: &Engine, tid: TxnId, sk: &str, row: &mut Vec<SqlValue>) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    ledger::prepare_insert(engine, &cat, tid, sk, row)?;
    let row_bytes = encode_storage_row(&cat, sk, row)?;
    let v_before = cat.storage_ref().table_version(sk);
    let rid = insert_physical_row(engine, &mut cat, tid, sk, row, row_bytes)?;
    let v_after = cat.storage_ref().table_version(sk);
    drop(cat);
    // PERF: conjuntos de chaves PK/UNIQUE/FK seguem em dia sem reconstruir (a proxima linha do lote os usa).
    perf_keys_after_insert(engine, sk, v_before, v_after, row, rid);
    Ok(())
}

fn insert_physical_row(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, sk: &str, row: &[SqlValue], row_bytes: Vec<u8>) -> CasResult<RowId> {
    let rid = cat.storage().insert_row_returning_id(sk, row_bytes.clone()).map_err(raft_user_dml_error)?;
    // Registre o undo antes dos índices, do lock da linha e do WAL, e antes de soltar o catálogo: sem ele a
    // linha pareceria confirmada às outras sessões.
    let undo = UndoEntry::Insert { table: sk.to_string(), page_id: rid.page_id, slot_id: rid.slot_id };
    let recorded = engine.txn.lock().unwrap().record_undo(tid, undo);
    recorded.or_else(|error| {
        undo_insert_strict(cat, sk, rid)?;
        Err(deterministic_dml_error(error))
    })?;
    // Antes de tudo que possa falhar: o desfazer do comando também vai ao WAL e precisa do que desfaz.
    engine.wal.lock().unwrap().append(tid.0, WalRecordType::Insert { table: sk.to_string(), data: row_bytes, rid: Some((rid.page_id, rid.slot_id)) })?;
    cat.storage().maintain_indexes_on_insert(sk, row, rid)?;
    // RowId novo, que ninguém mais viu: a trava sai na hora, e antes de soltar o catálogo.
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    lm.acquire(tid, LockResource::Row(sk.to_string(), rid.page_id, rid.slot_id), LockMode::Exclusive, 0)?;
    Ok(rid)
}

fn update_indexed_row(
    engine: &Engine,
    tid: TxnId,
    sk: &str,
    rid: RowId,
    old_bytes: &[u8],
    old_vals: &[SqlValue],
    new_vals: &mut Vec<SqlValue>,
) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    ledger::preserve_version(engine, &mut cat, tid, sk, old_vals, Some(new_vals))?;
    let new_bytes = encode_storage_row(&cat, sk, new_vals)?;
    let v_before = cat.storage_ref().table_version(sk);
    let new_rid = update_physical_row(engine, &mut cat, tid, sk, rid, (old_vals, old_bytes), (new_vals, new_bytes))?;
    let v_after = cat.storage_ref().table_version(sk);
    drop(cat);
    perf_keys_after_update(engine, sk, v_before, v_after, old_vals, new_vals, rid, new_rid);
    Ok(())
}

fn update_physical_row(
    engine: &Engine,
    cat: &mut CatalogManager,
    tid: TxnId,
    table: &str,
    rid: RowId,
    (old_vals, old_bytes): (&[SqlValue], &[u8]),
    (new_vals, new_bytes): (&[SqlValue], Vec<u8>),
) -> CasResult<RowId> {
    let new_rid = cat.storage().update_row(table, rid, new_bytes.clone()).map_err(raft_user_dml_error)?;
    cat.storage().keep_replaced_lobs(tid);
    // Registrar antes dos índices e do WAL: uma falha em qualquer um exige desfazer a linha.
    let txn = engine.txn.lock().unwrap();
    if new_rid != rid {
        txn.remap_undo_rows(tid, table, (rid.page_id, rid.slot_id), (new_rid.page_id, new_rid.slot_id));
    }
    txn.record_undo(tid, UndoEntry::Update {
        table: table.to_string(),
        page_id: new_rid.page_id,
        slot_id: new_rid.slot_id,
        old_row: old_bytes.to_vec(),
    }).map_err(deterministic_dml_error)?;
    // Como no INSERT: antes da trava e dos índices, que podem falhar.
    engine.wal.lock().unwrap().append(tid.0, wal_update(table, rid, new_rid, old_bytes.to_vec(), new_bytes))?;
    if new_rid != rid {
        // Como no INSERT: o RowId novo nasce travado.
        txn.lock_manager().acquire(tid, LockResource::Row(table.to_string(), new_rid.page_id, new_rid.slot_id), LockMode::Exclusive, 0)?;
    }
    drop(txn);
    cat.storage().maintain_indexes_on_update(table, (old_vals, rid), (new_vals, new_rid)).map_err(|error| {
        if matches!(error, CasError::Sql { number: 2601 | 2627, .. }) { error } else { deterministic_dml_error(error) }
    })?;
    Ok(new_rid)
}

// O heap guarda linhas maiores que uma página como LOB; limite de admissão antes de gravar heap ou WAL.
pub const MAX_RAFT_ROW_BYTES: usize = 1024 * 1024;
const MAX_RAFT_KEY_BYTES: usize = 1700;

fn encode_storage_row(cat: &CatalogManager, table: &str, values: &[SqlValue]) -> CasResult<Vec<u8>> {
    if !cassql_core::det::is_raft_sql_v3() { return Ok(serde_json::to_vec(values)?); }
    encode_raft_row(&cat.storage_ref().list_table_indexes(table), values)
}

fn nonfinite_raft_row() -> CasError {
    CasError::Sql { number: 8115, message: "O Raft não grava FLOAT ou REAL não finito.".into() }
}

fn encode_raft_row(indexes: &[StorageIndexMeta], values: &[SqlValue]) -> CasResult<Vec<u8>> {
    if values.iter().any(|value| match value {
        SqlValue::F32(value) => !value.is_finite(), SqlValue::F64(value) => !value.is_finite(), _ => false,
    }) { return Err(nonfinite_raft_row()); }
    let row = serde_json::to_vec(values)?;
    if row.len() > MAX_RAFT_ROW_BYTES { return alter_error(1701, "Linha serializada excede 1 MiB no Raft.".into()); }
    for index in indexes {
        check_raft_key_size(&index.column_indices, values)?;
    }
    Ok(row)
}

pub fn check_raft_key_size(columns: &[usize], values: &[SqlValue]) -> CasResult<()> {
    let key: Vec<_> = columns.iter().map(|&pos| values.get(pos).cloned().unwrap_or(SqlValue::Null)).collect();
    if cassql_storage::encode_key(&key).len() > MAX_RAFT_KEY_BYTES {
        return alter_error(1946, "Chave de índice serializada excede 1700 bytes no Raft.".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_update(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    top: Option<&TopClause>,
    (target, target_alias): (ObjectName, Option<String>),
    view: Option<&ViewTarget>,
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
        let in_from = match target_alias {
            Some(alias) => Some((alias, eval_from_and_where(engine, session, from, where_clause, &cte_map, None)?)),
            None => None,
        };
        let mut checked_clr = !cassql_catalog::has_clr_types();
        if !checked_clr && (from.is_empty() || in_from.is_some()) {
            let columns = in_from.as_ref().map_or_else(|| update_clr_bindings(&meta, &meta.name), |(_, rel)| rel.bindings.clone());
            let ctx = RowContext { columns, values: Vec::new(), outer: None };
            check_update_clr_assignments(engine, session, &meta, assignments, &ctx)?;
            checked_clr = true;
        }
        let mut deleted_rows = Vec::new();
        let mut inserted_rows = Vec::new();
        let mut updated_cnt = 0usize;
        let checks = temp_check_meta(&meta);
        let subqueries = eval::SubqScope::enter();
        let seen = std::cell::Cell::new(0);
        for row in &mut rows {
            check_pairs(engine, session, &seen)?;
            if let Some(lim) = limit {
                if updated_cnt >= lim {
                    break;
                }
            }
            let Some(rctx) =
                match_temp_row(engine, session, &meta, row, in_from.as_ref(), from, where_clause, &cte_map)?
            else {
                continue;
            };
            if !checked_clr {
                check_update_clr_assignments(engine, session, &meta, assignments, &rctx)?;
                checked_clr = true;
            }
            let old_row = row.clone();
            let new_row = apply_update_assignments(engine, session, &meta, &old_row, &rctx, assignments, &cte_map)?;
            if let Some(checks) = &checks {
                validate_temp_row(engine, session, checks, &[], &new_row)?;
            }
            *row = new_row.clone();
            deleted_rows.push(old_row);
            inserted_rows.push(new_row);
            updated_cnt += 1;
        }
        drop(subqueries);
        if updated_cnt != 0 {
            validate_temp_keys(engine, session, &meta, rows.iter())?;
        }
        finish_temp_dml_output(engine, session, tkey, meta, rows, output, (&inserted_rows, &deleted_rows), out)?;
        session.last_rowcount = updated_cnt as i64;
        out.rows_affected += updated_cnt;
        out.push_count(session, updated_cnt);
        out.message = format!("{} row(s) updated.", updated_cnt);
        return Ok(());
    }

        let meta = dml_table(engine, session, &target)?;
    check_clustered_access(&meta)?;
    ledger::check_change(&meta, true)?;
    for assignment in assignments { ledger::writable_column(&meta, update_column_name(&meta, &assignment.target))?; }
    let outside = target_alias.is_none() && !from.is_empty();
    let target_alias = target_alias.unwrap_or_else(|| match view {
        Some(view) => view.name.clone(),
        None if outside => target.name().to_string(),
        None => meta.name.clone(),
    });

    // RT: colunas atribuidas, para `IF UPDATE(col)` / COLUMNS_UPDATED() dentro do trigger.
    let assigned_cols: HashSet<String> = assignments
        .iter()
        .map(|a| update_column_name(&meta, &a.target).to_ascii_lowercase())
        .filter(|n| !n.starts_with('@'))
        .collect();
    let prev_trigger_cols = session.trigger_cols.replace(assigned_cols);
    let mut checked_clr = !cassql_catalog::has_clr_types();
    let mut check_clr = |sess: &SessionState, columns: &[ColumnBinding]| {
        if !checked_clr {
            let ctx = RowContext { columns: columns.to_vec(), values: Vec::new(), outer: None };
            check_update_clr_assignments(engine, sess, &meta, assignments, &ctx)?;
            checked_clr = true;
        }
        Ok(())
    };

    // RT: INSTEAD OF UPDATE substitui a operacao.
    if has_triggers(engine, &meta, CatTriggerEvent::Update, CatTriggerTiming::InsteadOf) {
        let r = with_dml_txn(engine, session, |tid, sess| {
            lock_wait(engine, sess, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentExclusive)?;
            check_dml_index_state(engine, &meta)?;
            let matches = lock_matches(engine, sess, tid, &meta.storage_key, limit, from.is_empty(), LockMode::Exclusive, |sess, rows| {
                collect_dml_matches(engine, sess, &meta, (&target_alias, view, outside), rows, from, where_clause, &cte_map, limit, Some(&mut check_clr))
            })?;
            let mut old_rows = Vec::new();
            let mut new_rows = Vec::new();
            for (_rid, _b, old_vals, rctx) in matches {
                let nv = apply_update_assignments(engine, sess, &meta, &old_vals, &rctx, assignments, &cte_map)?;
                old_rows.push(old_vals);
                new_rows.push(nv);
            }
            fire_triggers(
                engine, sess, &meta, CatTriggerEvent::Update, CatTriggerTiming::InsteadOf, &new_rows, &old_rows, out,
            )?;
            Ok(new_rows.len())
        });
        session.trigger_cols = prev_trigger_cols;
        let cnt = r?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) updated.", cnt);
        return Ok(());
    }

    let update_res = with_dml_txn(engine, session, |tid, sess| {
        lock_wait(
            engine,
            sess,
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive },
        )?;
        check_dml_index_state(engine, &meta)?;

        // Determine matching (RowId, old_vals, joined_RowContext)
        let matches = lock_matches(engine, sess, tid, &meta.storage_key, limit, from.is_empty(), LockMode::Exclusive, |sess, rows| {
            collect_dml_matches(engine, sess, &meta, (&target_alias, view, outside), rows, from, where_clause, &cte_map, limit, Some(&mut check_clr))
        })?;

        let keys = row_keys(engine, &meta);
        let mut del_out = Vec::with_capacity(matches.len());
        let mut ins_out = Vec::with_capacity(matches.len());

        // Atribuição simples: a expressão usa apenas a linha antiga; não há variáveis de saída nem modificadores.
        let converted = if let [assignment] = assignments {
            if assignment.op == cassql_sql_parser::AssignOp::Eq && assignment.target.parts.len() == 1
                && matches!(assignment.value, Expr::Literal(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Variable(_))
                && matches.len() > 1 {
                if let Some(index) = meta.columns.iter().position(|col| col.clr_type.is_some() && col.name.eq_ignore_ascii_case(assignment.target.name())) {
                    let mut values = matches.iter().map(|(_, _, _, row)| eval_expr(engine, sess, &assignment.value, row, &cte_map, None))
                        .collect::<CasResult<Vec<_>>>()?;
                    clr::coerce_udt_rows(engine, sess, meta.columns[index].clr_type.as_ref().unwrap(), &mut values)?;
                    Some((index, values.into_iter()))
                } else { None }
            } else { None }
        } else { None };
        let mut converted = converted;

        // Calcula todos os novos valores antes da primeira gravação: subconsultas no SET
        // precisam ler a tabela como estava antes deste UPDATE.
        let mut writes = Vec::with_capacity(matches.len());
        // Subconsulta que não depende da linha é calculada uma vez só, mesmo lendo a variável do `SET @v`.
        let subqueries = eval::SubqScope::enter();
        for (rid, old_bytes, old_vals, rctx) in matches {
            ensure_not_interrupted(engine, sess)?;
            let prepared = converted.as_mut().and_then(|(index, values)| values.next().map(|value| (*index, value)));
            let new_vals = apply_update_assignments_inner(engine, sess, &meta, &old_vals, &rctx, assignments, &cte_map, prepared)?;
            writes.push((rid, old_bytes, old_vals, new_vals));
        }
        drop(subqueries);
        for (rid, old_bytes, old_vals, mut new_vals) in writes {
            ensure_not_interrupted(engine, sess)?;
            lock_row_keys(engine, sess, tid, &keys, Some(&old_vals), Some(&new_vals))?;
            validate_row_constraints(engine, sess, &meta, &new_vals, Some((rid, &old_vals)))?;
            update_indexed_row(engine, tid, &meta.storage_key, rid, &old_bytes, &old_vals, &mut new_vals)?;

            del_out.push(old_vals);
            ins_out.push(new_vals);
        }
        let changes = del_out.iter().zip(&ins_out).map(|(old, new)| (old.into(), Some(new.into()))).collect();
        apply_referential_actions(engine, sess, tid, "UPDATE", &meta, changes)?;

        if let Some(oc) = output {
            emit_dml_output(engine, sess, oc, &meta, view, &ins_out, &del_out, out)?;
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

fn update_clr_bindings(meta: &TableMeta, alias: &str) -> Vec<ColumnBinding> {
    meta.columns.iter().map(|c| ColumnBinding { table_alias: Some(alias.to_owned()), column_name: c.name.clone(),
        unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new) }).collect()
}

fn check_update_clr_assignments(engine: &Engine, session: &SessionState, meta: &TableMeta,
    assignments: &[Assignment], ctx: &RowContext<'_>) -> CasResult<()> {
    for assign in assignments {
        let Some(source) = eval::udt_expr_type(engine, session, ctx, &assign.value)? else { continue };
        let name = assign.target.name();
        if name.starts_with('@') {
            procedural::check_clr_variable_assignment(session, name, &source)?;
        } else if update_udt_target(meta, &assign.target).is_none() {
            if let Some(col) = meta.columns.iter().find(|col| col.name.eq_ignore_ascii_case(name)) {
                eval::check_clr_assignment(&source, &col.type_name, col.clr_type.as_ref(), true)?;
            }
        }
    }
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
    apply_update_assignments_inner(engine, session, meta, old_vals, rctx, assignments, ctes, None)
}

#[allow(clippy::too_many_arguments)]
fn apply_update_assignments_inner(engine: &Engine, session: &mut SessionState, meta: &TableMeta, old_vals: &[SqlValue],
    rctx: &RowContext<'_>, assignments: &[Assignment], ctes: &CteMap, mut prepared: Option<(usize, SqlValue)>) -> CasResult<Vec<SqlValue>> {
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
            procedural::check_binary_var_assignment(session, &key, || eval::unicode_expr(engine, session, rctx, ctes, &assign.value))?;
            let cur = session.variables.get(&key).cloned().unwrap_or(SqlValue::Null);
            let next = apply_assign_op(&cur, assign.op, &rhs, || (procedural::operand_var_type(&session.variables, &key),
                eval::operand_type(engine, session, rctx, ctes, &assign.value)))?;
            let next = procedural::coerce_var_assignment(engine, session, &key, next)?;
            session.variables.insert(key, next);
            continue;
        }
        if let Some((index, member)) = update_udt_target(meta, &assign.target) {
            if assign.op != cassql_sql_parser::AssignOp::Eq { return Err(clr::udt_value_unavailable()); }
            let column = &meta.columns[index];
            ledger::writable_column(meta, &column.name)?;
            let value = eval_expr(engine, session, &assign.value, rctx, ctes, None)?;
            new_vals[index] = eval::set_udt_member(engine, session, column.clr_type.as_ref().unwrap(), member,
                new_vals[index].clone(), value)?;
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
        ledger::writable_column(meta, col_name)?;
        if fills_rowversion(&meta.columns[idx]) {
            return Err(CasError::Sql { number: 272, message: "Cannot update a timestamp column.".into() });
        }
        if let Some((index, value)) = prepared.take() {
            if index != idx { return Err(clr::udt_value_unavailable()); }
            new_vals[index] = value;
            continue;
        }
        let target_ty = parse_sql_type_str(&meta.columns[idx].type_name);
        let rhs = if matches!(assign.value, Expr::Default) {
            if let Some(ref def_sql) = meta.columns[idx].default_expr {
                eval_default(engine, session, meta, def_sql, rctx)?
            } else {
                SqlValue::Null
            }
        } else {
            eval_expr(engine, session, &assign.value, rctx, ctes, None)?
        };
        let computed = apply_assign_op(&new_vals[idx], assign.op, &rhs, || (Some(target_ty.clone()),
            eval::operand_type(engine, session, rctx, ctes, &assign.value)))?;
        new_vals[idx] = if let Some(ty) = &meta.columns[idx].clr_type {
            clr::coerce_udt(engine, session, ty, computed)?
        } else if computed.is_null() {
            SqlValue::Null
        } else {
            check_truncation(meta, &meta.columns[idx], &computed, &target_ty)?;
            let computed = eval::check_native_type(&meta.columns[idx].type_name, computed)?; // P3
            column_convert(&meta.columns[idx], &computed, &target_ty)?
        };
    }
    stamp_rowversion(meta, &mut new_vals);

    // Recompute any computed columns
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(meta.name.clone()),
            column_name: c.name.clone(),
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        })
        .collect();
    for (idx, col) in meta.columns.iter().enumerate() {
        if let Some(ref csql) = col.computed_expr {
            let cctx = RowContext {
                columns: bindings.clone(),
                values: new_vals.clone(),
                outer: None,
            };
            let value = sec::in_table_db(session, meta, |s| eval_sql_scalar_expr(engine, s, csql, &cctx))?;
            new_vals[idx] = ledger::computed_value(col, value)?;
        }
    }
    Ok(new_vals)
}

fn update_udt_target<'a>(meta: &TableMeta, target: &'a ObjectName) -> Option<(usize, &'a str)> {
    let [.., column, member] = target.parts.as_slice() else { return None };
    if meta.columns.iter().any(|col| col.name.eq_ignore_ascii_case(member)) { return None; }
    meta.columns.iter().position(|col| col.clr_type.is_some() && col.name.eq_ignore_ascii_case(column)).map(|index| (index, member.as_str()))
}

pub(crate) fn update_column_name<'a>(meta: &'a TableMeta, target: &'a ObjectName) -> &'a str {
    update_udt_target(meta, target).map_or_else(|| target.name(), |(i, _)| meta.columns[i].name.as_str())
}

#[allow(clippy::too_many_arguments)]
fn exec_delete(
    engine: &Engine,
    session: &mut SessionState,
    ctes: &[Cte],
    top: Option<&TopClause>,
    (target, target_alias): (ObjectName, Option<String>),
    view: Option<&ViewTarget>,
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
        let in_from = match target_alias {
            Some(alias) => Some((alias, eval_from_and_where(engine, session, from, where_clause, &cte_map, None)?)),
            None => None,
        };
        let mut kept = Vec::new();
        let mut deleted = Vec::new();
        let seen = std::cell::Cell::new(0);
        for row in rows {
            check_pairs(engine, session, &seen)?;
            let under_limit = limit.map(|l| deleted.len() < l).unwrap_or(true);
            let matches = under_limit
                && match_temp_row(engine, session, &meta, &row, in_from.as_ref(), from, where_clause, &cte_map)?.is_some();
            if matches {
                deleted.push(row);
            } else {
                kept.push(row);
            }
        }
        let cnt = deleted.len();
        finish_temp_dml_output(engine, session, tkey, meta, kept, output, (&[], &deleted), out)?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) deleted.", cnt);
        return Ok(());
    }

    let meta = dml_table(engine, session, &target)?;
    check_clustered_access(&meta)?;
    ledger::check_change(&meta, true)?;
    let outside = target_alias.is_none() && !from.is_empty();
    let target_alias = target_alias.unwrap_or_else(|| match view {
        Some(view) => view.name.clone(),
        None if outside => target.name().to_string(),
        None => meta.name.clone(),
    });

    // RT: INSTEAD OF DELETE substitui a operacao.
    if has_triggers(engine, &meta, CatTriggerEvent::Delete, CatTriggerTiming::InsteadOf) {
        let cnt = with_dml_txn(engine, session, |tid, sess| {
            lock_wait(engine, sess, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentExclusive)?;
            check_dml_index_state(engine, &meta)?;
            let matches = lock_matches(engine, sess, tid, &meta.storage_key, limit, from.is_empty(), LockMode::Exclusive, |sess, rows| {
                collect_dml_matches(engine, sess, &meta, (&target_alias, view, outside), rows, from, where_clause, &cte_map, limit, None)
            })?;
            let old_rows: Vec<Vec<SqlValue>> = matches.into_iter().map(|(_, _, v, _)| v).collect();
            fire_triggers(
                engine, sess, &meta, CatTriggerEvent::Delete, CatTriggerTiming::InsteadOf, &[], &old_rows, out,
            )?;
            Ok(old_rows.len())
        })?;
        session.last_rowcount = cnt as i64;
        out.rows_affected += cnt;
        out.push_count(session, cnt);
        out.message = format!("{} row(s) deleted.", cnt);
        return Ok(());
    }

    let deleted_rows = with_dml_txn(engine, session, |tid, sess| {
        lock_wait(
            engine,
            sess,
            tid,
            LockResource::Table(meta.storage_key.clone()),
            if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive },
        )?;
        check_dml_index_state(engine, &meta)?;

        let matches = lock_matches(engine, sess, tid, &meta.storage_key, limit, from.is_empty(), LockMode::Exclusive, |sess, rows| {
            collect_dml_matches(engine, sess, &meta, (&target_alias, view, outside), rows, from, where_clause, &cte_map, limit, None)
        })?;

        let delete_record = |rid: RowId, before: &[u8]| WalRecordType::Delete {
            table: meta.storage_key.clone(), page_id: rid.page_id, slot_id: rid.slot_id, before: before.to_vec(),
        };
        let deterministic = cassql_core::det::is_active();
        let keys = row_keys(engine, &meta);
        if deterministic && !matches.is_empty() {
            // Depois de registradas, as exclusões acontecem: a espera por chave não pode recusar uma delas no meio.
            for (_, _, old_vals, _) in &matches {
                lock_row_keys(engine, sess, tid, &keys, Some(old_vals), None)?;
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
            ensure_not_interrupted(engine, sess)?;
            lock_row_keys(engine, sess, tid, &keys, Some(&old_vals), None)?;
            let (v_before, v_after) = {
                let mut cat = engine.catalog.lock().unwrap();
                let v_before = cat.storage_ref().table_version(&meta.storage_key);
                if !deterministic || cassql_core::det::is_raft_sql_v2() {
                    ledger::preserve_version(engine, &mut cat, tid, &meta.storage_key, &old_vals, None)?;
                }
                if deterministic {
                    cat.storage().maintain_indexes_on_delete(&meta.storage_key, &old_vals, rid).map_err(deterministic_dml_error)?;
                    cat.storage().reserve_raft_delete(tid, &meta.storage_key, rid).map_err(deterministic_dml_error)?;
                } else {
                    delete_row_and_entries(&mut cat, &meta.storage_key, rid, &old_vals)?;
                    cat.storage().keep_replaced_lobs(tid);
                }
                // Antes de soltar o catálogo: sem o undo, a exclusão pareceria confirmada às outras sessões.
                engine.txn.lock().unwrap().record_undo(
                    tid,
                    UndoEntry::Delete {
                        table: meta.storage_key.clone(),
                        page_id: rid.page_id,
                        slot_id: rid.slot_id,
                        old_row: old_bytes.clone(),
                    },
                ).map_err(deterministic_dml_error)?;
                if !deterministic {
                    engine.wal.lock().unwrap().append(tid.0, delete_record(rid, &old_bytes))?;
                }
                (v_before, cat.storage_ref().table_version(&meta.storage_key))
            };
            // PERF: conjuntos de chaves UNIQUE seguem em dia (os demais reconstroem na proxima consulta).
            perf_keys_after_delete(engine, &meta.storage_key, v_before, v_after, &old_vals, rid);

            del_out.push(old_vals);
        }
        apply_referential_actions(engine, sess, tid, "DELETE", &meta, del_out.iter().map(|old| (old.into(), None)).collect())?;

        if let Some(oc) = output {
            emit_dml_output(engine, sess, oc, &meta, view, &[], &del_out, out)?;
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

/// Basta a intenção: a chave do pai já está travada, e só TRUNCATE e MERGE travam a filha inteira. No Raft nada espera.
fn lock_child_table(engine: &Engine, session: &SessionState, tid: TxnId, storage_key: &str) -> CasResult<()> {
    if cassql_core::det::is_raft_sql_v3() {
        return lock_wait(engine, session, tid, LockResource::Table(storage_key.to_string()), LockMode::Shared);
    }
    if cassql_core::det::is_active() {
        return Ok(());
    }
    lock_wait(engine, session, tid, LockResource::Table(storage_key.to_string()), LockMode::IntentShared)
}

/// Exclusão em cascata com a mesma reserva e a mesma ordem de WAL do DELETE Raft.
fn raft_delete_row(engine: &Engine, tid: TxnId, table: &str, rid: RowId, before: Vec<u8>, values: &[SqlValue]) -> CasResult<()> {
    {
        let mut wal = engine.wal.lock().unwrap();
        let record = WalRecordType::Delete { table: table.to_string(), page_id: rid.page_id, slot_id: rid.slot_id, before: before.clone() };
        let persisted = wal.append(tid.0, record).map(|_| ()).and_then(|()| wal.flush());
        if let Err(error) = persisted {
            wal.require_recovery("WAL de DELETE Raft em estado indeterminado.".into());
            return Err(deterministic_dml_error(error));
        }
    }
    let mut cat = engine.catalog.lock().unwrap();
    cat.storage().maintain_indexes_on_delete(table, values, rid).map_err(deterministic_dml_error)?;
    cat.storage().reserve_raft_delete(tid, table, rid).map_err(deterministic_dml_error)?;
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Delete {
        table: table.to_string(), page_id: rid.page_id, slot_id: rid.slot_id, old_row: before,
    }).map_err(deterministic_dml_error)
}

/// Tira a linha e as entradas dela nos índices. Primeiro os índices, que só falham antes de mudar alguma coisa.
fn delete_row_and_entries(cat: &mut CatalogManager, table: &str, rid: RowId, values: &[SqlValue]) -> CasResult<bool> {
    cat.storage().maintain_indexes_on_delete(table, values, rid)?;
    let deleted = cat.storage().delete_row(table, rid);
    if deleted.is_err() {
        let _ = cat.storage().restore_index_row(table, values, rid);
    }
    deleted
}

fn delete_indexed_row(engine: &Engine, tid: TxnId, table: &str, rid: RowId, before: Vec<u8>, values: &[SqlValue]) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    ledger::preserve_version(engine, &mut cat, tid, table, values, None)?;
    delete_physical_row(engine, &mut cat, tid, table, rid, (before, values))
}

fn delete_physical_row(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, table: &str, rid: RowId,
    (before, values): (Vec<u8>, &[SqlValue]),
) -> CasResult<()> {
    if cassql_core::det::is_raft_sql_v2() {
        let mut wal = engine.wal.lock().unwrap();
        wal.append(tid.0, WalRecordType::Delete { table: table.to_owned(), page_id: rid.page_id, slot_id: rid.slot_id, before: before.clone() })?;
        wal.flush()?;
        drop(wal);
        cat.storage().maintain_indexes_on_delete(table, values, rid).map_err(deterministic_dml_error)?;
        cat.storage().reserve_raft_delete(tid, table, rid).map_err(deterministic_dml_error)?;
        return engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Delete {
            table: table.to_owned(), page_id: rid.page_id, slot_id: rid.slot_id, old_row: before,
        }).map_err(deterministic_dml_error);
    }
    if !delete_row_and_entries(cat, table, rid, values)? {
        return Err(CasError::NotFound(format!("row {rid:?}")));
    }
    cat.storage().keep_replaced_lobs(tid);
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Delete {
        table: table.to_string(), page_id: rid.page_id, slot_id: rid.slot_id, old_row: before.clone(),
    })?;
    engine.wal.lock().unwrap().append(tid.0, WalRecordType::Delete {
        table: table.to_string(), page_id: rid.page_id, slot_id: rid.slot_id, before,
    })?;
    Ok(())
}

/// Linha alterada pelo comando ou por uma ação referencial: valores anteriores e novos (None: excluída).
type RowChange<'a> = (std::borrow::Cow<'a, [SqlValue]>, Option<std::borrow::Cow<'a, [SqlValue]>>);

/// Aplica `ON DELETE` e `ON UPDATE` das FKs que apontam para `meta`, nível a nível, depois que as linhas do comando já
/// mudaram e com as chaves delas travadas. A fila alcança todos os níveis e termina em ciclos e autorreferências, porque
/// a linha já excluída não é mais encontrada. NO ACTION é conferido no fim, sobre o que restou. O erro em qualquer nível
/// desfaz o comando inteiro, em `with_dml_txn`.
/// ponytail: uma varredura da filha por FK e nível; busca por índice quando hierarquias fundas em tabelas grandes pesarem.
fn apply_referential_actions(
    engine: &Engine,
    session: &mut SessionState,
    tid: TxnId,
    statement: &str,
    meta: &TableMeta,
    changes: Vec<RowChange<'_>>,
) -> CasResult<()> {
    let collation = session.collation;
    let mut no_action = Vec::new();
    let mut queue = VecDeque::from([(meta.clone(), changes, 0)]);
    while let Some((parent, changes, depth)) = queue.pop_front() {
        // Só alterações contam: as exclusões acabam sozinhas.
        if depth >= 32 {
            return Err(CasError::Sql {
                number: 217,
                message: "Maximum cascading foreign key update nesting level (32) exceeded.".into(),
            });
        }
        let tables = engine.catalog.lock().unwrap().list_tables_in_db(&parent.database, None);
        for child in &tables {
            for c in child.constraints.iter().filter(|c| !c.is_disabled) {
                let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, on_delete, on_update, .. } = &c.kind else {
                    continue;
                };
                if !(ref_schema.eq_ignore_ascii_case(&parent.schema) && ref_table.eq_ignore_ascii_case(&parent.name)) {
                    continue;
                }
                let (cols, parent_cols) = fk_columns(child, columns, &parent, ref_columns);
                if cols.is_empty() {
                    continue;
                }

                // Chaves que deixaram de existir no pai: valor anterior, valor novo e ação.
                let key = |row: &[SqlValue]| -> Vec<SqlValue> {
                    parent_cols.iter().map(|&i| row.get(i).cloned().unwrap_or(SqlValue::Null)).collect()
                };
                let moved: Vec<_> = changes
                    .iter()
                    .map(|(old, new)| (key(old), new.as_deref().map(key), if new.is_some() { on_update } else { on_delete }))
                    .filter(|(old, new, _)| {
                        !old.iter().any(|v| v.is_null())
                            && new.as_ref().is_none_or(|new| old.iter().zip(new).any(|(a, b)| !sql_value_eq_for_grouping(a, b, collation)))
                    })
                    .collect();
                if moved.is_empty() {
                    continue;
                }
                lock_child_table(engine, session, tid, &child.storage_key)?;
                let (mut targets, mut refused) = (HashMap::new(), Vec::new());
                for (old, new, action) in moved {
                    // PERF: sonda no conjunto de chaves da filha; só varre a tabela se alguma linha referencia o pai.
                    if !perf_key_exists(engine, &child.storage_key, &cols, collation, &old, false, None)? {
                        continue;
                    }
                    if *action == CatRefAction::NoAction {
                        refused.push(old);
                    } else {
                        targets.insert(sql_value_group_key(&old, collation), (action, new));
                    }
                }
                if !refused.is_empty() {
                    no_action.push((child.clone(), c.name.clone(), cols.clone(), parent.storage_key.clone(), parent_cols.clone(), refused));
                }
                if targets.is_empty() {
                    continue;
                }

                lock_wait(engine, session, tid, LockResource::Table(child.storage_key.clone()), LockMode::IntentExclusive)?;
                check_dml_index_state(engine, child)?;
                let referencing = lock_matches(engine, session, tid, &child.storage_key, None, true, LockMode::Exclusive, |_, rows| {
                    let mut matching = Vec::new();
                    for (rid, raw) in rows {
                        let vals = ledger::decode_row(child, &raw)?;
                        if targets.contains_key(&perf_key_bytes(&vals, &cols, collation)) {
                            matching.push((rid, raw, vals, RowContext::empty()));
                        }
                    }
                    Ok((matching, false))
                })?;
                let keys = row_keys(engine, child);
                let mut next: Vec<RowChange<'_>> = Vec::new();
                for (rid, raw, old, _) in referencing {
                    let (action, new_key) = &targets[&perf_key_bytes(&old, &cols, collation)];
                    if **action == CatRefAction::Cascade && new_key.is_none() {
                        lock_row_keys(engine, session, tid, &keys, Some(&old), None)?;
                        if cassql_core::det::is_active() {
                            raft_delete_row(engine, tid, &child.storage_key, rid, raw, &old)?;
                        } else {
                            delete_indexed_row(engine, tid, &child.storage_key, rid, raw, &old)?;
                        }
                        next.push((old.into(), None));
                        continue;
                    }
                    let mut vals = old.clone();
                    // Esta FK é conferida mesmo que o valor padrão seja o da própria linha excluída.
                    let mut others = old.clone();
                    for (pos, &ci) in cols.iter().enumerate() {
                        let value = match (action, new_key) {
                            (CatRefAction::Cascade, Some(new_key)) => new_key[pos].clone(),
                            (CatRefAction::SetDefault, _) => match &child.columns[ci].default_expr {
                                Some(sql) => eval_default(engine, session, child, sql, &RowContext::empty())?,
                                None => SqlValue::Null,
                            },
                            _ => SqlValue::Null,
                        };
                        vals[ci] = if value.is_null() {
                            SqlValue::Null
                        } else {
                            implicit_convert(&value, &parse_sql_type_str(&child.columns[ci].type_name)).unwrap_or(value)
                        };
                        others[ci] = SqlValue::Null;
                    }
                    stamp_rowversion(child, &mut vals);
                    lock_row_keys(engine, session, tid, &keys, Some(&old), Some(&vals))?;
                    validate_row_constraints(engine, session, child, &vals, Some((rid, &others)))?;
                    update_indexed_row(engine, tid, &child.storage_key, rid, &raw, &old, &mut vals)?;
                    next.push((old.into(), Some(vals.into())));
                }
                if !next.is_empty() {
                    let depth = depth + usize::from(next.iter().any(|(_, new)| new.is_some()));
                    queue.push_back((child.clone(), next, depth));
                }
            }
        }
    }

    for (child, constraint, cols, parent, parent_cols, keys) in no_action {
        for key in keys {
            // A referência pode ter saído por outro caminho, ou a chave ter passado para outra linha do pai.
            if perf_key_exists(engine, &child.storage_key, &cols, collation, &key, false, None)?
                && !perf_key_exists(engine, &parent, &parent_cols, collation, &key, false, None)?
            {
                return Err(CasError::Sql {
                    number: 547,
                    message: format!(
                        "The {statement} statement conflicted with the REFERENCE constraint \"{constraint}\". The conflict occurred in table \"{}.{}\".",
                        child.schema, child.name
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Tabelas, subconsultas e funções do FROM, inclusive as de JOIN entre parênteses.
fn from_items<'a>(from: &'a [TableWithJoins], out: &mut Vec<&'a TableFactor>) {
    for twj in from {
        for item in std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)) {
            match item {
                TableFactor::NestedJoin(inner) => from_items(std::slice::from_ref(inner.as_ref()), out),
                item => out.push(item),
            }
        }
    }
}

/// Alias do item do FROM ou, sem ele, o nome da tabela. O segundo valor diz se é alias.
fn exposed_name(item: &TableFactor) -> Option<(&str, bool)> {
    match item {
        TableFactor::Table { alias: Some(a), .. } | TableFactor::Derived { alias: Some(a), .. }
        | TableFactor::TableFunction { alias: Some(a), .. } => Some((&a.name, true)),
        TableFactor::Table { name, .. } => Some((name.name(), false)),
        _ => None,
    }
}

/// O que um UPDATE ou DELETE grava, e com que nome as linhas dele saem do FROM (None: o alvo não está lá). É a única regra, para a
/// conferência de permissão e para quem executa: separadas, conferiam uma tabela e gravavam outra (COR-33). Como no SQL Server, o
/// nome de uma parte é primeiro o de um item do FROM, e só depois o de uma tabela.
/// ponytail: CTE, subconsulta ou função como alvo pelo FROM dá 4405; o SQL Server grava na tabela de dentro.
pub(crate) fn dml_target(
    engine: &Engine,
    session: &SessionState,
    ctes: &[Cte],
    target: &ObjectName,
    from: &[TableWithJoins],
) -> CasResult<(ObjectName, Option<String>)> {
    if from.is_empty() {
        return Ok((target.clone(), None));
    }
    let err = |number, message| Err(CasError::Sql { number, message });
    let is_cte = |n: &ObjectName| n.parts.len() == 1 && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(n.name()));
    let mut items = Vec::new();
    from_items(from, &mut items);
    let table = |item: &TableFactor| match item {
        TableFactor::Table { name, .. } if !is_cte(name) => Some(name.clone()),
        _ => None,
    };
    let same_name: Vec<(&TableFactor, bool)> = items.iter()
        .filter_map(|item| exposed_name(item).filter(|(n, _)| n.eq_ignore_ascii_case(target.name())).map(|(_, alias)| (*item, alias)))
        .collect();
    let shown = |item: &TableFactor| table(item).unwrap_or_else(|| target.clone()).full_name();
    let clash = |(a, a_alias): (String, bool), (b, b_alias): (String, bool)| match (a_alias, b_alias) {
        (true, true) => err(1011, format!("The correlation name '{}' is specified multiple times in a FROM clause.", target.name())),
        (false, false) => err(1013, format!(
            "The objects \"{a}\" and \"{b}\" in the FROM clause have the same exposed names. Use correlation names to distinguish them."
        )),
        _ => err(1012, format!("The correlation name '{}' has the same exposed name as table '{}'.", target.name(), if a_alias { b } else { a })),
    };
    if let [a, b, ..] = same_name.as_slice() {
        return clash((shown(a.0), a.1), (shown(b.0), b.1));
    }

    let cat = engine.catalog.lock().unwrap();
    let resolve = |n: &ObjectName| {
        if n.parts.len() == 1 && n.name().starts_with(['#', '@']) {
            return (String::new(), String::new(), n.name().to_lowercase());
        }
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, n);
        (db.to_lowercase(), schema.to_lowercase(), name.to_lowercase())
    };
    // Sem alias, a tabela lida por sinônimo sai com o nome dela.
    let row_name = |item: &TableFactor, name: &ObjectName| match exposed_name(item) {
        Some((alias, true)) => alias.to_string(),
        _ => {
            let (db, schema, real) = resolve(name);
            cat.get_table_in_db(&db, &schema, &real).map_or_else(|| name.name().to_string(), |t| t.name.clone())
        }
    };
    if let ([(item, _)], 1) = (same_name.as_slice(), target.parts.len()) {
        let name = table(item).ok_or_else(|| not_updatable(target.name()))?;
        let alias = row_name(item, &name);
        return Ok((name, Some(alias)));
    }
    if is_cte(target) {
        return Err(not_updatable(target.name()));
    }
    // O alvo pelo nome próprio: as linhas dele são as da mesma tabela no FROM, seja qual for o alias.
    let key = resolve(target);
    let same: Vec<(&TableFactor, ObjectName)> =
        items.iter().filter_map(|item| Some((*item, table(item)?))).filter(|(_, name)| resolve(name) == key).collect();
    let mut bare = same.iter().filter(|(item, _)| exposed_name(item).is_some_and(|(_, alias)| !alias));
    match (bare.next(), same.as_slice()) {
        (Some((item, name)), _) | (None, [(item, name)]) => Ok((target.clone(), Some(row_name(item, name)))),
        (None, [_, _, ..]) => err(8154, format!("The table '{}' is ambiguous.", target.full_name())),
        (None, []) => match same_name.first() {
            Some((item, alias)) => clash((target.full_name(), false), (shown(item), *alias)),
            None => Ok((target.clone(), None)),
        },
    }
}

/// Tabela do catálogo gravada por um UPDATE ou DELETE, já resolvida por `dml_target`.
fn dml_table(engine: &Engine, session: &SessionState, target: &ObjectName) -> CasResult<TableMeta> {
    let cat = engine.catalog.lock().unwrap();
    let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, target);
    cat.get_table_in_db(&db, &schema, &name).cloned().ok_or_else(|| CasError::Sql {
        number: 208,
        message: format!("Invalid object name '{}'.", target.full_name()),
    })
}

pub(crate) fn check_clustered_access(table: &TableMeta) -> CasResult<()> {
    if let Some(index) = table.disabled_clustered_index() {
        return alter_error(8655, format!("The query processor is unable to produce a plan because the index '{}' on table or view '{}' is disabled.", index.name, table.name));
    }
    Ok(())
}

fn check_dml_index_state(engine: &Engine, before: &TableMeta) -> CasResult<()> {
    let cat = engine.catalog.lock().unwrap();
    if let Some(current) = cat.get_table_in_db(&before.database, &before.schema, &before.name) {
        check_clustered_access(current)?;
        if before.storage_key == current.storage_key && before.constraints == current.constraints && before.indexes == current.indexes {
            return Ok(());
        }
    }
    alter_error(STALE_TABLE, format!("The definition of object '{}' has changed since it was compiled.", before.name))
}

/// Linha de `#temp` ou `@t` escolhida pelo FROM e pelo WHERE, com as colunas do FROM. None: não escolhida.
/// CAT2: `UPDATE #t SET .. FROM outra_tabela x WHERE x.k = #t.k` (SMO DiscoverDependencies): a FROM é avaliada por linha com a linha
/// da #temp como contexto externo; usa a 1ª linha casada. Com a #temp na própria FROM, `in_from` traz a FROM já avaliada, uma vez só.
/// ponytail: sem produto cartesiano/ordem; várias linhas casadas => só a primeira (como o SQL Server, indeterminado).
#[allow(clippy::too_many_arguments)]
fn match_temp_row(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    row: &[SqlValue],
    in_from: Option<&(String, query::RelTable)>,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    ctes: &CteMap,
) -> CasResult<Option<RowContext<'static>>> {
    let columns = meta.columns.iter()
        .map(|c| ColumnBinding { table_alias: Some(meta.name.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
        .collect();
    let mut rctx = RowContext { columns, values: row.to_vec(), outer: None };
    if from.is_empty() {
        let keep = where_clause.map_or(Ok(true), |wc| eval_bool(engine, session, wc, &rctx, ctes, None))?;
        return Ok(keep.then_some(rctx));
    }
    let Some((alias, joined)) = in_from else {
        let joined = eval_from_and_where(engine, session, from, where_clause, ctes, Some(&rctx))?;
        let Some(first) = joined.rows.into_iter().next() else { return Ok(None) };
        rctx.columns.extend(joined.bindings);
        rctx.values.extend(first);
        return Ok(Some(rctx));
    };
    // a própria #temp listada na FROM (`UPDATE #t1 SET .. FROM #t1 JOIN ..`) deve ser a MESMA linha
    let own: Vec<Option<usize>> = meta.columns.iter()
        .map(|c| joined.bindings.iter().position(|b| {
            b.column_name.eq_ignore_ascii_case(&c.name) && b.table_alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(alias))
        }))
        .collect();
    let same_row = |read: &&Vec<SqlValue>| own.iter().zip(row).all(|(p, value)| {
        p.is_some_and(|p| (read[p].is_null() && value.is_null()) || read[p] == *value)
    });
    let found = joined.rows.iter().find(same_row);
    Ok(found.map(|read| RowContext { columns: joined.bindings.clone(), values: read.clone(), outer: None }))
}

/// Linha a alterar: posição, imagem gravada, valores e contexto de avaliação (com as colunas da junção, se houver).
type DmlMatch = (RowId, Vec<u8>, Vec<SqlValue>, RowContext<'static>);
type HeapRows = Vec<(RowId, Vec<u8>)>;

/// Trava cuja espera segue o SET LOCK_TIMEOUT da sessão, e que o KILL e o cancelamento do cliente interrompem. Nunca chamar com
/// o catálogo preso. O deadlock condena a transação da sessão, também quando `tid` é outra, só da leitura: as travas saem quando ela
/// é desfeita. Condenada, não trava mais nada para gravar. Se a permissão mudou enquanto esperava a tabela, o comando recomeça e a
/// confere de novo; na espera por linha ou chave ele segue, como no SQL Server.
fn lock_wait(engine: &Engine, session: &SessionState, tid: TxnId, resource: LockResource, mode: LockMode) -> CasResult<()> {
    if cassql_core::det::is_local_query() { return Err(raft_read_mutation()); }
    if !matches!(mode, LockMode::IntentShared | LockMode::Shared) && engine.is_doomed(session) {
        return Err(uncommittable_txn_error());
    }
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let grant = lm.acquire_checked(tid, resource.clone(), mode, session.lock_wait_ms(), &lock_wait_check(engine, session))
    .inspect_err(|e| {
        if let (CasError::Sql { number: 1205, .. }, Some(tid)) = (e, session.current_txn) {
            let _ = engine.txn.lock().unwrap().mark_uncommittable(tid);
        }
    })?;
    if let LockResource::Table(key) = resource {
        let cat = engine.catalog.lock().unwrap();
        if !cat.storage_ref().has_table(&key) {
            return Err(missing_table(&cat, &key));
        }
        let table = if grant.waited { cat.find_table_by_storage_key(&key).cloned() } else { None };
        drop(cat);
        if table.is_some_and(|t| sec::permissions_changed(engine, session, &t.database)) {
            return Err(CasError::Sql { number: STALE_TABLE, message: "As permissões mudaram enquanto o comando esperava a tabela. Repita o comando.".into() });
        }
    }
    Ok(())
}

fn raft_read_mutation() -> CasError {
    CasError::Sql { number: 40510, message: "Leitura local Raft não pode abrir transação nem adquirir trava SQL.".into() }
}

fn lock_wait_check<'a>(engine: &'a Engine, session: &'a SessionState) -> impl Fn() -> CasResult<()> + 'a {
    #[cfg(debug_assertions)]
    let started = Instant::now();
    #[cfg(debug_assertions)]
    let unavailable_since = std::cell::Cell::new([None; 3]);
    move || {
        ensure_not_interrupted(engine, session)?;
        #[cfg(debug_assertions)]
        {
            let now = Instant::now();
            let threshold = std::time::Duration::from_secs(2);
            if now.duration_since(started) > threshold {
                let mut unavailable = unavailable_since.get();
                for (i, (mutex, available)) in [
                    ("catalog", engine.catalog.try_lock().is_ok()),
                    ("wal", engine.wal.try_lock().is_ok()),
                    ("txn", engine.txn.try_lock().is_ok()),
                ].into_iter().enumerate() {
                    if available {
                        unavailable[i] = None;
                    } else if now.duration_since(*unavailable[i].get_or_insert(now)) > threshold {
                        return Err(CasError::Invalid(format!("espera com trava global presa: {mutex}")));
                    }
                }
                unavailable_since.set(unavailable);
            }
        }
        Ok(())
    }
}

pub(crate) const STALE_TABLE: i32 = 2801;

/// Espera por trava que terminou sem ela: deadlock, prazo, KILL, cancelamento ou tabela que mudou. Quem tenta de outro jeito ao
/// receber um erro não pode engolir estes.
pub(crate) fn is_wait_error(e: &CasError) -> bool {
    matches!(e, CasError::Sql { number: 596 | 1205 | 1222 | 3617 | STALE_TABLE, .. })
        || matches!(e, CasError::Sql { number: 976, .. }) && cassql_core::det::is_local_query()
}

/// A tabela foi regravada em outra chave, ou apagada, depois que o comando leu a definição dela: cabe repetir. Se o catálogo
/// ainda usa a chave, o armazenamento se perdeu, e repetir daria no mesmo.
fn missing_table(cat: &CatalogManager, key: &str) -> CasError {
    let name = key.rsplit_once('#').map_or(key, |(name, _)| name);
    if cat.find_table_by_storage_key(key).is_some() {
        return CasError::Storage(format!("As linhas da tabela '{name}' não foram encontradas no armazenamento. Restaure o banco de um backup."));
    }
    CasError::Sql { number: STALE_TABLE, message: format!("The definition of object '{name}' has changed since it was compiled.") }
}

/// Voltas de `lock_matches`. Só há volta nova depois que outra transação terminou de mexer numa linha esperada.
const DML_ROUNDS: usize = 100;

/// Linhas a alterar, já travadas e com o valor que valia depois da trava: quem calculasse sobre o que leu antes de esperar
/// apagaria a alteração da outra transação. São candidatas as linhas cujo valor atual ou cujo último valor confirmado
/// atende a `collect`, inclusive as excluídas por transação ainda aberta. `by_row`: `collect` decide linha a linha (sem
/// junção), então basta reavaliar as travadas. `collect` devolve também se alguma linha da junção ficou sem correspondente.
#[allow(clippy::too_many_arguments)]
fn lock_matches(
    engine: &Engine,
    session: &mut SessionState,
    tid: TxnId,
    sk: &str,
    limit: Option<usize>,
    by_row: bool,
    mode: LockMode,
    mut collect: impl FnMut(&mut SessionState, HeapRows) -> CasResult<(Vec<DmlMatch>, bool)>,
) -> CasResult<Vec<DmlMatch>> {
    if cassql_core::det::is_active() {
        // No Raft a tabela inteira já está travada.
        let rows = engine.catalog.lock().unwrap().storage_ref().scan_rows_with_ids(sk)?;
        return Ok(collect(session, rows)?.0);
    }
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let row_lock = |rid: &RowId| LockResource::Row(sk.to_string(), rid.page_id, rid.slot_id);
    let mut held: HashSet<RowId> = HashSet::new();
    for _ in 0..DML_ROUNDS {
        let (version, rows, others) = {
            let cat = engine.catalog.lock().unwrap();
            let others = engine.txn.lock().unwrap().other_active_undo(Some(tid));
            (cat.storage_ref().table_version(sk), cat.storage_ref().scan_rows_with_ids(sk)?, others)
        };
        // Linhas em disputa e o último valor confirmado de cada uma (None: inserida por transação aberta).
        let mut pending: HashMap<RowId, Option<Vec<u8>>> = HashMap::new();
        for entry in others.into_iter().rev() {
            match entry {
                UndoEntry::Insert { table, page_id, slot_id } if table == sk => {
                    pending.insert(RowId::new(page_id, slot_id), None);
                }
                UndoEntry::Update { table, page_id, slot_id, old_row } | UndoEntry::Delete { table, page_id, slot_id, old_row }
                    if table == sk =>
                {
                    pending.insert(RowId::new(page_id, slot_id), Some(old_row));
                }
                _ => {}
            }
        }
        let (dirty, mut confirmed): (HeapRows, HeapRows) = rows.into_iter().partition(|(rid, _)| pending.contains_key(rid));
        confirmed.extend(pending.iter().filter_map(|(rid, image)| Some((*rid, image.clone()?))));

        // A junção lê a tabela por conta própria: precisa ver as mesmas imagens entregues a `collect`.
        let level = session.isolation_level;
        if level == IsolationLevel::ReadUncommitted {
            session.isolation_level = IsolationLevel::ReadCommitted;
        }
        let first = collect(session, confirmed);
        session.isolation_level = level;
        let (mut matches, missed) = first?;
        let mut wait: Vec<RowId> = matches.iter().map(|m| m.0).collect();
        if !dirty.is_empty() && limit.is_none_or(|limit| matches.len() < limit) {
            let all: Vec<RowId> = dirty.iter().map(|(rid, _)| *rid).collect();
            session.isolation_level = IsolationLevel::ReadUncommitted;
            let outer = std::mem::replace(&mut session.sees_pending, true);
            let seen = collect(session, dirty);
            session.sees_pending = outer;
            session.isolation_level = level;
            match seen {
                // Aqui sobram linhas da junção sem correspondente: só as em disputa foram entregues.
                Ok((found, _)) => wait.extend(found.iter().map(|m| m.0)),
                // O valor não confirmado pode até falhar na avaliação: quem decide é o valor que ficar.
                Err(_) => wait.extend(all),
            }
            let mut seen = HashSet::new();
            wait.retain(|rid| seen.insert(*rid));
        }
        for rid in &wait {
            if !held.contains(rid) {
                lock_wait(engine, session, tid, row_lock(rid), mode)?;
                held.insert(*rid);
            }
        }

        let clean = wait.iter().all(|rid| !pending.contains_key(rid));
        let mut now: HeapRows = Vec::new();
        let unchanged = {
            let cat = engine.catalog.lock().unwrap();
            let unchanged = clean && cat.storage_ref().table_version(sk) == version;
            if !unchanged {
                for rid in &wait {
                    if let Some(raw) = cat.storage_ref().get_row(*rid)? {
                        now.push((*rid, raw));
                    }
                }
            }
            unchanged
        };
        let mut stable = unchanged
            || clean && !missed && now.len() == wait.len() && now.iter().zip(&matches).all(|(row, m)| row.1 == m.1);
        if !stable && by_row && now.len() == wait.len() {
            matches = collect(session, now.clone())?.0;
            stable = limit.is_none_or(|limit| matches.len() >= limit);
        }
        // Linha que sumiu (excluída ou mudou de RowId) ou deixou de atender não fica presa.
        let keep: HashSet<RowId> =
            if stable { matches.iter().map(|m| m.0).collect() } else { now.iter().map(|(rid, _)| *rid).collect() };
        held.retain(|rid| keep.contains(rid) || {
            lm.release(tid, &row_lock(rid));
            false
        });
        if stable {
            return Ok(matches);
        }
    }
    Err(CasError::Sql {
        number: 1222,
        message: format!("Lock request time out period exceeded: the rows of '{sk}' kept changing. Rerun the statement."),
    })
}


#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn collect_dml_matches(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    (target_alias, view, outside): (&str, Option<&ViewTarget>, bool),
    all_target_rows: Vec<(RowId, Vec<u8>)>,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    ctes: &CteMap,
    limit: Option<usize>,
    check_bindings: Option<&mut dyn FnMut(&SessionState, &[ColumnBinding]) -> CasResult<()>>,
) -> CasResult<(Vec<DmlMatch>, bool)> {
    let bindings = update_clr_bindings(meta, target_alias);

    if from.is_empty() || outside {
        let shown = view.map(|v| (v, v.shown(meta)));
        let own = || shown.as_ref().map(|(_, shown)| {
                shown.iter().map(|(name, i)| ColumnBinding { table_alias: Some(target_alias.to_string()), column_name: name.clone(), unicode: unicode_type(&meta.columns[*i].type_name), exact: exact_type(&meta.columns[*i].type_name), clr_type: meta.columns[*i].clr_type.clone().map(Arc::new), }).collect()
            });
        let pairs = if outside {
            let own = own().unwrap_or_else(|| bindings.clone());
            let pairs = query::OutsidePairs::new(engine, session, from, where_clause, ctes, &own)?;
            if let Some(check_bindings) = check_bindings.filter(|_| cassql_catalog::has_clr_types()) {
                let columns: Vec<_> = own.into_iter().chain(pairs.bindings().iter().cloned()).collect();
                check_bindings(session, &columns)?;
            }
            Some(pairs)
        } else {
            if let Some(check_bindings) = check_bindings.filter(|_| cassql_catalog::has_clr_types()) {
                check_bindings(session, own().as_deref().unwrap_or(&bindings))?;
            }
            None
        };
        let mut out = Vec::new();
        for (rid, raw) in all_target_rows {
            if let Some(lim) = limit {
                if out.len() >= lim {
                    break;
                }
            }
            let mut vals = ledger::decode_row(meta, &raw)?;
            if vals.len() < meta.columns.len() {
                vals.resize(meta.columns.len(), SqlValue::Null);
            }
            let rctx = match &shown {
                None => RowContext { columns: bindings.clone(), values: vals.clone(), outer: None },
                Some((view, shown)) => {
                    if let Some((alias, filter)) = &view.filter {
                        let columns = meta.columns.iter()
                            .map(|c| ColumnBinding { table_alias: Some(alias.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
                            .collect();
                        let base = RowContext { columns, values: vals.clone(), outer: None };
                        if !eval_bool(engine, session, filter, &base, &CteMap::new(), None)? {
                            continue;
                        }
                    }
                    // O comando só enxerga as colunas da view, com os nomes dela.
                    RowContext {
                        columns: shown.iter()
                            .map(|(name, i)| ColumnBinding { table_alias: Some(target_alias.to_string()), column_name: name.clone(), unicode: unicode_type(&meta.columns[*i].type_name), exact: exact_type(&meta.columns[*i].type_name), clr_type: meta.columns[*i].clr_type.clone().map(Arc::new), })
                            .collect(),
                        values: shown.iter().map(|(_, i)| vals[*i].clone()).collect(),
                        outer: None,
                    }
                }
            };
            let matched = match (&pairs, where_clause) {
                (Some(pairs), _) => pairs.first(engine, session, rctx, ctes)?,
                (None, Some(wc)) => eval_bool(engine, session, wc, &rctx, ctes, None)?.then_some(rctx),
                (None, None) => Some(rctx),
            };
            if let Some(rctx) = matched {
                out.push((rid, raw, vals, rctx));
            }
        }
        return Ok((out, false));
    }

    // DML with FROM / JOIN: evaluate the FROM+WHERE join result, then match each joined row back to its target RowId
    let joined = eval_from_and_where(engine, session, from, where_clause, ctes, None)?;
    if let Some(check_bindings) = check_bindings { check_bindings(session, &joined.bindings)?; }
    let target_col_positions: Vec<Option<usize>> = meta
        .columns
        .iter()
        .map(|mc| {
            let name = view.map_or_else(|| mc.name.clone(), |v| v.base_column(&mc.name));
            joined
                .bindings
                .iter()
                .position(|b| {
                    b.column_name.eq_ignore_ascii_case(&name)
                        && b.table_alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(target_alias))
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
            let mut v = ledger::decode_row(meta, &raw)?;
            if v.len() < meta.columns.len() {
                v.resize(meta.columns.len(), SqlValue::Null);
            }
            Ok((rid, raw, v))
        })
        .collect::<CasResult<_>>()?;

    let same_row = |tvals: &[SqlValue], jrow: &[SqlValue]| {
        target_col_positions
            .iter()
            .enumerate()
            .all(|(ci, pos_opt)| match pos_opt {
                Some(jp) => {
                    sql_value_eq_for_grouping(&tvals[ci], &jrow[*jp], collation)
                }
                None => true,
            })
    };
    let mut matched_rids: HashSet<RowId> = HashSet::new();
    let mut missed = false;
    let mut out = Vec::new();
    let seen = Default::default();
    for jrow in joined.rows {
        if let Some(lim) = limit {
            if out.len() >= lim {
                break;
            }
        }
        let mut found = false;
        for (rid, raw, tvals) in &decoded_targets {
            check_pairs(engine, session, &seen)?;
            if matched_rids.contains(rid) {
                continue;
            }
            if same_row(tvals, &jrow) {
                found = true;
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
        // A junção leu a linha com outro valor (não a que já casou, nem a ausente de um OUTER JOIN): a tabela mudou no meio.
        missed = missed
            || !found
                && target_col_positions.iter().flatten().any(|jp| !jrow[*jp].is_null())
                && !decoded_targets.iter().any(|(rid, _, tvals)| matched_rids.contains(rid) && same_row(tvals, &jrow));
    }
    Ok((out, missed))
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
    let temp_key = (target.parts.len() == 1 && target.name().starts_with(['#', '@']))
        .then(|| target.name().to_ascii_lowercase());
    let meta = if let Some(key) = &temp_key {
        session.temp_tables.get(key).map(|(meta, _)| meta.clone()).ok_or_else(|| CasError::Sql {
            number: 208, message: format!("Invalid object name '{}'.", target.full_name()),
        })?
    } else {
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
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        })
        .collect();

    if cassql_catalog::has_clr_types() {
        let source_ctx = RowContext { columns: src_rel.bindings.clone(), values: Vec::new(), outer: None };
        let target_ctx = RowContext { columns: t_bindings.clone(), values: Vec::new(), outer: None };
        let matched_ctx = RowContext { columns: t_bindings.iter().chain(&src_rel.bindings).cloned().collect(), values: Vec::new(), outer: None };
        for clause in clauses {
            match clause {
                MergeClause::NotMatchedByTarget { columns, values, .. } => {
                    for (index, expr) in values.iter().enumerate() {
                        if let Some(source) = eval::udt_expr_type(engine, session, &source_ctx, expr)? {
                            check_insert_clr_assignment(session, &meta, columns, index, &source)?;
                        }
                    }
                }
                MergeClause::Matched { action: MergeMatchedAction::Update(assignments), .. } =>
                    check_update_clr_assignments(engine, session, &meta, assignments, &matched_ctx)?,
                MergeClause::NotMatchedBySource { action: MergeMatchedAction::Update(assignments), .. } =>
                    check_update_clr_assignments(engine, session, &meta, assignments, &target_ctx)?,
                _ => {}
            }
        }
    }

    let events = [("INSERT", CatTriggerEvent::Insert), ("UPDATE", CatTriggerEvent::Update), ("DELETE", CatTriggerEvent::Delete)];
    let mut used = [false; 3];
    let mut update_columns = HashSet::new();
    for clause in clauses {
        match clause {
            MergeClause::NotMatchedByTarget { .. } => used[0] = true,
            MergeClause::Matched { action, .. } | MergeClause::NotMatchedBySource { action, .. } => match action {
                MergeMatchedAction::Update(assignments) => {
                    used[1] = true;
                    update_columns.extend(assignments.iter().map(|a| a.target.name().to_ascii_lowercase()).filter(|n| !n.starts_with('@')));
                }
                MergeMatchedAction::Delete => used[2] = true,
            },
        }
    }
    // Como no UPDATE e no DELETE: a recusa do Ledger vale mesmo quando nenhuma linha casa.
    if used[1] || used[2] { ledger::check_change(&meta, true)?; }
    for column in &update_columns { ledger::writable_column(&meta, column)?; }
    let mut updated_temp_rows = None;
    let check_instead_of = |tid: Option<TxnId>| -> CasResult<CatTriggerTiming> {
        let needed = used.iter().filter(|&&uses| uses).count();
        let substitutes = events.iter().zip(used).filter(|((_, event), uses)|
            tid.is_some() && *uses && has_triggers(engine, &meta, *event, CatTriggerTiming::InsteadOf)).count();
        if substitutes != 0 && substitutes != needed {
            return Err(CasError::Sql { number: 5316, message:
                "The target table of a MERGE statement must have INSTEAD OF triggers for all actions specified in the MERGE statement when it has an INSTEAD OF trigger for any of those actions.".into() });
        }
        Ok(if substitutes == 0 { CatTriggerTiming::After } else { CatTriggerTiming::InsteadOf })
    };
    let mut merge = |tid: Option<TxnId>, sess: &mut SessionState, out: &mut ExecResult| {
        if tid.is_some() {
            check_instead_of(tid)?;
        }
        if let Some(tid) = tid {
            lock_wait(engine, sess, tid, LockResource::Table(meta.storage_key.clone()), LockMode::Exclusive)?;
            check_dml_index_state(engine, &meta)?;
        }
        let timing = check_instead_of(tid)?;
        let writes = tid.filter(|_| timing == CatTriggerTiming::After);
        let keys = writes.map(|tid| (tid, row_keys(engine, &meta)));

        let target_rows: Vec<(RowId, Vec<u8>, Vec<SqlValue>)> = if let Some(key) = &temp_key {
            sess.temp_tables[key].1.iter().map(|row| (RowId::new(0, 0), Vec::new(), row.clone())).collect()
        } else {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?.into_iter().map(|(rid, raw)| {
                let mut row = ledger::decode_row(&meta, &raw)?;
                if row.len() < meta.columns.len() { row.resize(meta.columns.len(), SqlValue::Null); }
                Ok((rid, raw, row))
            }).collect::<CasResult<_>>()?
        };
        let mut staged_changes = Vec::new();

        let mut combined_bindings = t_bindings.clone();
        combined_bindings.extend(src_rel.bindings.clone());

        let mut target_matched = vec![false; target_rows.len()];
        let mut target_changed = vec![false; target_rows.len()];
        let mut ins_rows: Vec<Vec<SqlValue>> = Vec::new();
        let mut del_rows: Vec<Vec<SqlValue>> = Vec::new();
        let mut actions: Vec<&'static str> = Vec::new();
        let mut affected = 0usize;

        let sk = &meta.storage_key;
        let eval_action = |sess: &mut SessionState, action: &MergeMatchedAction, tvals: &[SqlValue], ctx: &RowContext<'_>|
         -> CasResult<(&'static str, Vec<SqlValue>)> {
            match action {
                MergeMatchedAction::Update(assigns) => {
                    Ok(("UPDATE", apply_update_assignments(engine, sess, &meta, tvals, ctx, assigns, &cte_map)?))
                }
                MergeMatchedAction::Delete => Ok(("DELETE", vec![SqlValue::Null; meta.columns.len()])),
            }
        };

        let seen = std::cell::Cell::new(0);
        for srow in &src_rel.rows {
            ensure_not_interrupted(engine, sess)?;
            let mut src_matched_any = false;
            for (ti, (_, _, tvals)) in target_rows.iter().enumerate() {
                if temp_key.is_some() {
                    check_pairs(engine, sess, &seen)?;
                }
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
                        if std::mem::replace(&mut target_changed[ti], true) {
                            return Err(CasError::Sql { number: 8672, message:
                                "The MERGE statement attempted to UPDATE or DELETE the same row more than once.".into() });
                        }
                        let (name, values) = eval_action(sess, action, tvals, &rctx)?;
                        staged_changes.push((Some(ti), affected));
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
                        let built = build_row_for_insert(engine, sess, &meta, columns, &eval_vals, temp_key.is_some(), false)?;
                        staged_changes.push((None, affected));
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
        for (ti, (_, _, tvals)) in target_rows.iter().enumerate() {
            ensure_not_interrupted(engine, sess)?;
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
                    let (name, values) = eval_action(sess, action, tvals, &tctx)?;
                    staged_changes.push((Some(ti), affected));
                    del_rows.push(tvals.clone());
                    ins_rows.push(values);
                    actions.push(name);
                    affected += 1;
                    break;
                }
            }
        }

        // ON, WHEN e as expressões das ações leem o estado anterior ao MERGE.
        if let Some((tid, keys)) = keys {
            for &(target, index) in &staged_changes {
                ensure_not_interrupted(engine, sess)?;
                let new = &mut ins_rows[index];
                if let Some(target) = target {
                    let (rid, old_bytes, old) = &target_rows[target];
                    if actions[index] == "DELETE" {
                        lock_row_keys(engine, sess, tid, &keys, Some(old), None)?;
                        delete_indexed_row(engine, tid, sk, *rid, old_bytes.clone(), old)?;
                    } else {
                        lock_row_keys(engine, sess, tid, &keys, Some(old), Some(new))?;
                        validate_row_constraints(engine, sess, &meta, new, Some((*rid, old)))?;
                        update_indexed_row(engine, tid, sk, *rid, old_bytes, old, new)?;
                    }
                } else {
                    lock_row_keys(engine, sess, tid, &keys, None, Some(new))?;
                    validate_row_constraints(engine, sess, &meta, new, None)?;
                    insert_indexed_row(engine, tid, sk, new)?;
                }
            }
            let changes = actions.iter().zip(del_rows.iter().zip(&ins_rows)).filter(|(action, _)| **action != "INSERT")
                .map(|(action, (old, new))| (old.into(), (*action == "UPDATE").then(|| new.into()))).collect();
            apply_referential_actions(engine, sess, tid, "MERGE", &meta, changes)?;
        }

        if let Some(key) = &temp_key {
            let rows = finish_temp_merge(engine, sess, &meta, key, target_rows.into_iter().map(|(_, _, row)| row).collect(),
                &staged_changes, &ins_rows, &del_rows, &actions, output, out)?;
            updated_temp_rows = Some(rows);
            return Ok(affected);
        }
        if let Some(oc) = output {
            emit_output_clause_ex(engine, sess, oc, &meta, &ins_rows, &del_rows, Some(&actions), out)?;
        }
        for (name, event) in events {
            if !has_triggers(engine, &meta, event, timing) {
                continue;
            }
            let mut inserted = Vec::new();
            let mut deleted = Vec::new();
            for (index, action) in actions.iter().enumerate().filter(|(_, action)| **action == name) {
                if *action != "DELETE" { inserted.push(ins_rows[index].clone()); }
                if *action != "INSERT" { deleted.push(del_rows[index].clone()); }
            }
            if inserted.is_empty() && deleted.is_empty() {
                continue;
            }
            sess.last_rowcount = affected as i64;
            let columns = (event == CatTriggerEvent::Update).then(|| update_columns.clone());
            let previous = std::mem::replace(&mut sess.trigger_cols, columns);
            let result = fire_triggers(engine, sess, &meta, event, timing, &inserted, &deleted, out);
            sess.trigger_cols = previous;
            result?;
            if sess.current_txn.is_none() {
                break;
            }
        }
        Ok(affected)
    };
    let total_affected = if temp_key.is_some() {
        let previous = (session.scope_identity.clone(), session.last_identity.clone(), session.variables.clone());
        let writes_persistent = output.and_then(|o| o.into_table.as_ref()).is_some_and(|target|
            target.parts.len() != 1 || !target.name().starts_with(['#', '@']));
        let mut run = |sess: &mut SessionState| {
            let affected = merge(None, sess, out)?;
            ensure_not_interrupted(engine, sess)?;
            Ok(affected)
        };
        let result = if writes_persistent {
            with_dml_txn(engine, session, |_, sess| run(sess))
        } else {
            session.with_temp_output_undo(run)
        };
        result.inspect_err(|_| {
            session.scope_identity = previous.0;
            session.last_identity = previous.1;
            session.variables = previous.2;
        })?
    } else {
        with_dml_txn(engine, session, |tid, sess| merge(Some(tid), sess, out))?
    };
    if let (Some(key), Some(rows)) = (temp_key, updated_temp_rows) {
        session.replace_temp_rows(&key, rows);
    }

    session.last_rowcount = total_affected as i64;
    out.rows_affected += total_affected;
    out.push_count(session, total_affected);
    out.message = format!("{} row(s) merged.", total_affected);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_temp_merge(
    engine: &Engine, session: &mut SessionState, meta: &TableMeta, key: &str, rows: Vec<Vec<SqlValue>>,
    changes: &[(Option<usize>, usize)], inserted: &[Vec<SqlValue>], deleted: &[Vec<SqlValue>], actions: &[&str],
    output: Option<&OutputClause>, out: &mut ExecResult,
) -> CasResult<Vec<Vec<SqlValue>>> {
    let mut rows: Vec<_> = rows.into_iter().map(Some).collect();
    let checks = temp_check_meta(meta);
    for &(index, change) in changes {
        ensure_not_interrupted(engine, session)?;
        let replaced = if actions[change] == "DELETE" {
            None
        } else {
            let row = &inserted[change];
            if let Some(checks) = &checks {
                validate_temp_row(engine, session, checks, &[], row)?;
            }
            Some(row.clone())
        };
        if let Some(index) = index { rows[index] = replaced; } else { rows.push(replaced); }
    }
    let rows: Vec<_> = rows.into_iter().flatten().collect();
    validate_temp_keys(engine, session, meta, rows.iter())?;

    ensure_not_interrupted(engine, session)?;
    if let Some(output) = output {
        let same_target = output.into_table.as_ref().is_some_and(|target|
            target.parts.len() == 1 && target.name().eq_ignore_ascii_case(key));
        if same_target {
            session.remember_temp_table(key);
            let entry = session.temp_tables.get_mut(key).expect("alvo temporário conferido");
            let old = std::mem::replace(&mut entry.1, rows);
            let mark = session.temp_state.output_undo.len();
            let result = emit_output_clause_ex(engine, session, output, meta, inserted, deleted, Some(actions), out);
            session.temp_state.output_undo.truncate(mark);
            let rows = std::mem::replace(&mut session.temp_tables.get_mut(key).unwrap().1, old);
            return result.map(|()| rows);
        }
        emit_output_clause_ex(engine, session, output, meta, inserted, deleted, Some(actions), out)?;
    }
    Ok(rows)
}

fn temp_check_meta(meta: &TableMeta) -> Option<TableMeta> {
    if meta.columns.iter().all(|col| col.nullable)
        && !meta.constraints.iter().any(|c| !c.is_disabled && matches!(c.kind, ConstraintKind::Check { .. }))
    {
        return None;
    }
    let mut checks = meta.clone();
    checks.constraints.retain(|c| matches!(c.kind, ConstraintKind::Check { .. }));
    Some(checks)
}

fn validate_temp_keys<'a>(engine: &Engine, session: &SessionState, meta: &TableMeta, rows: impl Iterator<Item = &'a Vec<SqlValue>> + Clone) -> CasResult<()> {
    for c in meta.constraints.iter().filter(|c| !c.is_disabled) {
        let (columns, primary) = match &c.kind {
            ConstraintKind::PrimaryKey { columns, .. } => (columns, true),
            ConstraintKind::Unique { columns, .. } => (columns, false),
            _ => continue,
        };
        let indexes = positions(meta, columns);
        let mut keys = HashSet::new();
        for row in rows.clone() {
            ensure_not_interrupted(engine, session)?;
            if primary && indexes.iter().any(|&i| row.get(i).is_none_or(SqlValue::is_null)) {
                return alter_error(515, format!("Cannot insert NULL into PRIMARY KEY constraint '{}'.", c.name));
            }
            if !keys.insert(perf_key_bytes(row, &indexes, session.collation)) {
                return alter_error(2627, format!("Violation of {} constraint '{}'. Cannot insert duplicate key in object '{}'.",
                    if primary { "PRIMARY KEY" } else { "UNIQUE KEY" }, c.name, meta.name));
            }
        }
    }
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
        session.remember_temp_table(&key);
        if let Some((meta, rows)) = session.temp_tables.get_mut(&key) {
            rows.clear();
            if session.current_txn.is_none() {
                for column in &mut meta.columns {
                    if column.is_identity { column.identity_has_generated = false; }
                }
            }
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

    if meta.ledger.is_some() {
        ledger::local_only()?;
        return Err(ledger::error(37360, "TRUNCATE TABLE não é permitido em tabelas Ledger."));
    }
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
    with_dml_txn(engine, session, |tid, sess| {
        lock_wait(engine, sess, tid, LockResource::Table(meta.storage_key.clone()), LockMode::Exclusive)?;
        let rows = {
            let cat = engine.catalog.lock().unwrap();
            cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?
        };
        for (rid, old_bytes) in rows {
            ensure_not_interrupted(engine, sess)?;
            let old_vals: Vec<SqlValue> = serde_json::from_slice(&old_bytes).unwrap_or_default();
            delete_indexed_row(engine, tid, &meta.storage_key, rid, old_bytes, &old_vals)?;
        }
        if cassql_core::det::captures_raft_v4_counters() && meta.columns.iter().any(|column| column.is_identity) {
            let (key, _, _) = engine.catalog.lock().unwrap().raft_identity_key(&db, &schema, &tbl_name)?;
            sess.raft_identity_resets.insert(key, (0, false));
        }
        Ok(())
    })?;
    // Reset IDENTITY column back to seed (next insert will generate seed!).
    // ponytail: dentro de BEGIN TRAN o contador nao e revertido por ROLLBACK, entao nao reiniciamos nesse caso.
    if !in_explicit_txn && !cassql_core::det::captures_raft_v4_counters() && meta.columns.iter().any(|c| c.is_identity) {
        let mut cat = engine.catalog.lock().unwrap();
        cat.reset_identity(&db, &schema, &tbl_name)?;
    }

    out.message = format!("Table '{}.{}' truncated.", meta.schema, meta.name);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_temp_dml_output(engine: &Engine, session: &mut SessionState, key: String, meta: TableMeta, rows: Vec<Vec<SqlValue>>,
    output: Option<&OutputClause>, (inserted, deleted): (&[Vec<SqlValue>], &[Vec<SqlValue>]), out: &mut ExecResult) -> CasResult<()> {
    ensure_not_interrupted(engine, session)?;
    if let Some(output) = output {
        session.remember_temp_table(&key);
        let old = std::mem::replace(&mut session.temp_tables.get_mut(&key).unwrap().1, rows);
        let result = if output.into_table.as_ref().is_some_and(|target| target.parts.len() == 1 && target.name().starts_with(['#', '@'])) {
            session.with_temp_output_undo(|sess| {
                let mark = sess.temp_state.output_undo.len();
                emit_output_clause(engine, sess, output, &meta, inserted, deleted, out)?;
                ensure_not_interrupted(engine, sess)?;
                if output.into_table.as_ref().is_some_and(|target| target.name().eq_ignore_ascii_case(&key)) {
                    // O undo do próprio comando já repõe a origem inteira.
                    sess.temp_state.output_undo.truncate(mark);
                }
                Ok(())
            })
        } else {
            emit_output_clause(engine, session, output, &meta, inserted, deleted, out)
        };
        if let Err(error) = result {
            session.temp_tables.get_mut(&key).unwrap().1 = old;
            return Err(error);
        }
    } else {
        session.replace_temp_rows(&key, rows);
    }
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
    let temp_destination = output.into_table.as_ref().filter(|target| target.parts.len() == 1 && target.name().starts_with(['#', '@']))
        .map(|target| target.name().to_ascii_lowercase());
    if let Some((dm, _)) = temp_destination.as_ref().and_then(|key| session.temp_tables.get(key)) {
        if dm.constraints.iter().any(|c| !c.is_disabled && matches!(c.kind, ConstraintKind::Check { .. })) {
            return alter_error(333, format!("The target table '{}' of the OUTPUT INTO clause cannot have any enabled check constraints.", dm.name));
        }
    }
    let check_clr = output.into_table.is_some() && cassql_catalog::has_clr_types();
    if n == 0 && !check_clr {
        return Ok(());
    }

    let mut bindings = Vec::new();
    let mut col_types = Vec::new();
    for c in &meta.columns {
        bindings.push(ColumnBinding {
            table_alias: Some("inserted".into()),
            column_name: c.name.clone(),
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        });
        col_types.push(TypedColumn {
            name: c.name.clone(),
            sql_type: c.sql_type(parse_sql_type_str),
            nullable: c.nullable,
        });
    }
    for c in &meta.columns {
        bindings.push(ColumnBinding {
            table_alias: Some("deleted".into()),
            column_name: c.name.clone(),
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        });
        col_types.push(TypedColumn {
            name: c.name.clone(),
            sql_type: c.sql_type(parse_sql_type_str),
            nullable: c.nullable,
        });
    }

    let mut out_cols: Vec<TypedColumn> = Vec::new();
    let type_context = check_clr.then(|| RowContext {
        columns: bindings.clone(), values: Vec::new(), outer: None,
    });
    enum OutSpec {
        Direct(usize),
        Expr(Expr),
    }
    let mut specs = Vec::new();

    for item in &output.items {
        match item {
            SelectItem::Wildcard => {
                for (i, tc) in col_types[..meta.columns.len()].iter().enumerate() {
                    if meta.column_hidden(&tc.name) { continue; }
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
                    if meta.column_hidden(&meta.columns[i].name) { continue; }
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
                let clr_type = type_context.as_ref().map(|ctx| eval::udt_expr_type(engine, session, ctx, expr)).transpose()?.flatten();
                out_cols.push(TypedColumn {
                    name,
                    sql_type: clr_type.map_or_else(|| query::infer_known_col_type(expr, &bindings, &col_types)
                        .filter(|ty| matches!(ty, SqlType::ClrUdt(_))).unwrap_or(SqlType::NVarChar { max: None }),
                        |ty| SqlType::ClrUdt(Box::new(ty))),
                    nullable: true,
                });
                specs.push(OutSpec::Expr(expr.clone()));
            }
            _ => {}
        }
    }
    if n == 0 && !out_cols.iter().any(|col| matches!(col.sql_type, SqlType::ClrUdt(_))) { return Ok(()); }

    let empty_ctes = CteMap::new();
    let mut out_rows = Vec::with_capacity(n);
    for i in 0..n {
        let mut vals = inserted
            .get(i)
            .cloned()
            .unwrap_or_else(|| vec![SqlValue::Null; meta.columns.len()]);
        vals.resize(meta.columns.len(), SqlValue::Null);
        vals.extend(
            deleted
                .get(i)
                .cloned()
                .unwrap_or_else(|| vec![SqlValue::Null; meta.columns.len()]),
        );
        vals.resize(2 * meta.columns.len(), SqlValue::Null);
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
        if !matches!(tc.sql_type, SqlType::ClrUdt(_)) {
            tc.sql_type = query::infer_column_type_from_rows(&out_rows, ci, tc.sql_type.clone());
        }
    }

    if let Some(ref into_tbl) = output.into_table {
        // Linhas do OUTPUT no destino pelas colunas de `INTO t (c1, c2)` (ou todas, na ordem), convertidas ao tipo de cada coluna
        // como num INSERT (245, 2628). Antes iam por posição e sem conversão: `OUTPUT inserted.id INTO log(s)` gravava número em
        // `varchar`, e `'abcdef'` entrava em `varchar(3)` (NEO4B r18).
        let to_dest = |dm: &TableMeta, rows: Vec<Vec<SqlValue>>| -> CasResult<Vec<Vec<SqlValue>>> {
            let idx: Vec<usize> = if output.into_columns.is_empty() {
                dm.columns.iter().enumerate().filter(|(_, col)| dm.ledger_generated(&col.name).is_none() && !dm.ledger_column_dropped(&col.name))
                    .map(|(i, _)| i).collect()
            } else {
                output
                    .into_columns
                    .iter()
                    .map(|c| {
                        ledger::writable_column(dm, c)?;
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
            if check_clr {
                for (&i, source) in idx.iter().zip(&out_cols) {
                    if let SqlType::ClrUdt(source) = &source.sql_type {
                        let col = &dm.columns[i];
                        eval::check_clr_assignment(source, &col.type_name, col.clr_type.as_ref(), true)?;
                    }
                }
            }
            rows.into_iter()
                .map(|r| {
                    let mut full = vec![SqlValue::Null; dm.columns.len()];
                    for (v, &i) in r.into_iter().zip(&idx) {
                        if let Some(udt) = &dm.columns[i].clr_type {
                            full[i] = clr::coerce_udt(engine, session, udt, v)?;
                            continue;
                        }
                        let ty = parse_sql_type_str(&dm.columns[i].type_name);
                        if !v.is_null() {
                            check_truncation(dm, &dm.columns[i], &v, &ty)?;
                            full[i] = column_convert(&dm.columns[i], &v, &ty)?;
                        }
                    }
                    Ok(full)
                })
                .collect()
        };
        if let Some(tkey) = temp_destination {
                if let Some((dm, existing)) = session.temp_tables.get(&tkey) {
                let conv = to_dest(dm, out_rows)?;
                if conv.is_empty() { return Ok(()); }
                validate_temp_keys(engine, session, dm, existing.iter().chain(&conv))?;
                ensure_not_interrupted(engine, session)?;
                let len = existing.len();
                let object_id = dm.object_id;
                session.remember_temp_output(&tkey, len, object_id, conv.len());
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
                check_clustered_access(&cm)?;
                let mut out_rows = to_dest(&cm, out_rows)?;
                if out_rows.is_empty() { return Ok(()); }
                // Colunas fora da lista recebem IDENTITY e DEFAULT, como num INSERT: nulas, repetiriam a chave no índice.
                for (i, col) in cm.columns.iter().enumerate() {
                    if output.into_columns.is_empty() || output.into_columns.iter().any(|c| c.eq_ignore_ascii_case(&col.name)) {
                        continue;
                    }
                    for row in &mut out_rows {
                        let value = if col.is_identity {
                            let mut cat = engine.catalog.lock().unwrap();
                            SqlValue::I64(cat.next_identity_in_db(&cm.database, &cm.schema, &cm.name)?)
                        } else if let Some(def_sql) = &col.default_expr {
                            eval_default(engine, session, &cm, def_sql, &RowContext::empty())?
                        } else {
                            continue;
                        };
                        if let Some(udt) = &col.clr_type {
                            row[i] = clr::coerce_udt(engine, session, udt, value)?;
                        } else if !value.is_null() {
                            row[i] = column_convert(col, &value, &parse_sql_type_str(&col.type_name))?;
                        }
                    }
                }
                // Na transação do comando; numa própria quando a origem é #temp ou @tabela fora de transação.
                with_dml_txn(engine, session, |tid, sess| {
                    let mode = if cassql_core::det::is_active() { LockMode::Exclusive } else { LockMode::IntentExclusive };
                    lock_wait(engine, sess, tid, LockResource::Table(cm.storage_key.clone()), mode)?;
                    check_dml_index_state(engine, &cm)?;
                    let keys = row_keys(engine, &cm);
                    for row in &mut out_rows {
                        lock_row_keys(engine, sess, tid, &keys, None, Some(row))?;
                        validate_row_constraints(engine, sess, &cm, row, None)?;
                        insert_indexed_row(engine, tid, &cm.storage_key, row)?;
                    }
                    Ok(())
                })?;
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
    let c = engine.auth.caller(session.session_id, &session.login_name);
    // sob EXECUTE AS USER os papéis de servidor do login não valem
    if c.as_user.is_none() && session_is_sysadmin(engine, session) {
        return true;
    }
    if let Some(info) = engine.auth.get_login(&session.login_name).filter(|_| c.as_user.is_none()) {
        if info
            .server_roles
            .iter()
            .any(|r| r.eq_ignore_ascii_case("dbcreator"))
        {
            return true;
        }
    }
    engine.auth.is_dbo(&c, db)
        || (c.as_user.is_none()
            && engine
                .auth
                .database_owner(db)
                .eq_ignore_ascii_case(&c.login))
}

/// O banco gravado pela instrução precisa estar aberto e aceitar gravação. Ele pode não ser o atual: nome de três partes ou sinônimo.
/// ALTER DATABASE e RESTORE ficam de fora: são eles que tiram o banco desse estado.
fn check_write_targets(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    if let Statement::Clr(stmt) = stmt {
        return check_writable(engine, session, clr::ddl_database(&session.current_db, stmt));
    }
    let output = |output: &Option<OutputClause>| output.as_ref().and_then(|output| output.into_table.clone());
    // Gravação de linhas segue o sinônimo, como em quem a executa.
    let rows = match stmt {
        Statement::Insert { table, output: into, .. } | Statement::Merge { target: table, output: into, .. } => Some((table.clone(), output(into))),
        Statement::TruncateTable { table } => Some((table.clone(), None)),
        Statement::Update { ctes, target, from, output: into, .. } | Statement::Delete { ctes, target, from, output: into, .. } => {
            Some((dml_target(engine, session, ctes, target, from)?.0, output(into)))
        }
        _ => None,
    };
    if let Some((table, into)) = rows {
        let event = match stmt {
            Statement::Insert { .. } => Some(CatTriggerEvent::Insert),
            Statement::Update { .. } => Some(CatTriggerEvent::Update),
            Statement::Delete { .. } => Some(CatTriggerEvent::Delete),
            _ => None,
        };
        if matches!(stmt, Statement::TruncateTable { .. }) && !session_object(&table) {
            let cat = engine.catalog.lock().unwrap();
            let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, &table);
            if cat.get_table_in_db(&db, &schema, &name).and_then(|table| table.ledger.as_ref())
                .is_some_and(|ledger| ledger.kind == cassql_catalog::LedgerType::History || ledger.dropped) {
                return Err(ledger::error(13545, format!("TRUNCATE TABLE não é permitido no histórico nem na tabela Ledger removida '{name}'.")));
            }
        }
        check_write_target(engine, session, &table, event)?;
        change_set::check_table(engine, session, &table)?;
        return into.map_or(Ok(()), |into| {
            check_write_target(engine, session, &into, None)?;
            change_set::check_table(engine, session, &into)
        });
    }
    // Os demais mexem no próprio objeto do nome, inclusive quando ele é um sinônimo.
    let names: Vec<&ObjectName> = match stmt {
        Statement::Query(q) => query::leftmost_select_into(&q.body).into_iter().filter(|name| !name.name().starts_with('#')).collect(),
        Statement::CreateIndex { table: name, .. } | Statement::DropIndex { table: Some(name), .. } | Statement::AlterIndex { table: name, .. }
        | Statement::EnableDisableTrigger { on: Some(name), .. } | Statement::CreateTable { name, .. } | Statement::AlterTable { name, .. }
        | Statement::CreateView { name, .. } | Statement::AlterView { name, .. } | Statement::CreateProcedure { name, .. } | Statement::AlterProcedure { name, .. }
        | Statement::CreateFunction { name, .. } | Statement::AlterFunction { name, .. } | Statement::CreateTrigger { name, .. } | Statement::AlterTrigger { name, .. }
        | Statement::CreateSequence { name, .. } | Statement::AlterSequence { name, .. } | Statement::CreateSynonym { name, .. }
        | Statement::DropSynonym { name, .. } | Statement::CreateType { name, .. } | Statement::AlterSchema { transfer: name, .. } => vec![name],
        Statement::DropTable { names, .. } | Statement::DropView { names, .. } | Statement::DropProcedure { names, .. } | Statement::DropFunction { names, .. }
        | Statement::DropTrigger { names, .. } | Statement::DropSequence { names, .. } | Statement::DropType { names, .. } => names.iter().collect(),
        // Permissão de servidor não fica no banco.
        Statement::Permission { permissions, class, .. } if matches!(class.as_deref(), Some("LOGIN" | "SERVER ROLE" | "ENDPOINT"))
            || permissions.iter().all(|name| name.parse::<cassql_auth::Permission>().is_ok_and(|item| item.is_server_level())) => return Ok(()),
        Statement::CryptoDdl { verb, .. } if !matches!(verb.as_str(), "CREATE" | "ALTER" | "DROP") => return Ok(()),
        Statement::CreateSchema { .. } | Statement::DropSchema { .. } | Statement::DropIndex { table: None, .. } | Statement::EnableDisableTrigger { on: None, .. }
        | Statement::AlterAuthorization { schema: Some(_), .. } | Statement::CreateUser { .. } | Statement::AlterUser { .. } | Statement::DropUser { .. } | Statement::CreateRole { .. } | Statement::AlterRole { .. }
        | Statement::DropRole { .. } | Statement::Permission { .. } | Statement::CryptoDdl { .. } => return check_writable(engine, session, &session.current_db),
        _ => return Ok(()),
    };
    for name in names.into_iter().filter(|name| !session_object(name)) {
        let db = name.database().unwrap_or(&session.current_db);
        check_writable(engine, session, db)?;
        if let Some(table) = engine.catalog.lock().unwrap().get_table_in_db(db, name.schema().unwrap_or("dbo"), name.name()) {
            // No ALTER TABLE, `alter_table` confere a Ledger depois do 37375.
            if !(matches!(stmt, Statement::AlterTable { .. }) && table.ledger.is_some() || ledger_guarded_ddl(table, stmt)) {
                table.ensure_user_writable()?;
            }
        }
    }
    Ok(())
}

/// Na Ledger, índice e `ENABLE/DISABLE TRIGGER` quem confere é `guard_ddl`, que vale também para o histórico e a removida.
fn ledger_guarded_ddl(table: &TableMeta, stmt: &Statement) -> bool {
    table.ledger.is_some() && matches!(stmt, Statement::CreateIndex { .. } | Statement::DropIndex { .. } | Statement::AlterIndex { .. }
        | Statement::EnableDisableTrigger { .. })
}

/// Tabela ou procedure temporária e variável de tabela: ficam na sessão, e não num banco.
fn session_object(name: &ObjectName) -> bool { name.parts.len() == 1 && name.name().starts_with(['#', '@']) }

/// Alvo de gravação de linhas, com sinônimo. Pela view, o banco gravado é o da tabela dela, e o da view só precisa estar aberto;
/// com INSTEAD OF quem grava é o gatilho, conferido em cada comando dele.
fn check_write_target(engine: &Engine, session: &SessionState, target: &ObjectName, event: Option<CatTriggerEvent>) -> CasResult<()> {
    if session_object(target) { return Ok(()); }
    let (database, view) = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, target);
        ledger::check_view_dml(&cat, &db, &schema, &name)?;
        let table = cat.get_table_in_db(&db, &schema, &name);
        if let Some(table) = table { table.ensure_user_writable()?; }
        let view = match (table, cat.get_view_in_db(&db, &schema, &name)) {
            (None, Some(view)) => {
                let instead_of = cat.list_triggers_for_table(&db, &schema, &view.name).iter().any(|t| {
                    !t.is_disabled && t.timing == CatTriggerTiming::InsteadOf && event.as_ref().is_some_and(|event| t.events.contains(event))
                });
                Some((view.definition_sql.clone(), instead_of))
            }
            _ => None,
        };
        (db, view)
    };
    let Some((definition, instead_of)) = view else { return check_writable(engine, session, &database) };
    check_database_open(engine, session, &database, false)?;
    let Some(Statement::Query(q)) = parse_sql(&definition)?.into_iter().next() else { return Ok(()) };
    let Some((_, base)) = query::simple_view(&q).filter(|_| !instead_of) else { return Ok(()) };
    let cat = engine.catalog.lock().unwrap();
    let (db, schema, name) = resolve_object_with_synonym(&cat, &database, base);
    if let Some(table) = cat.get_table_in_db(&db, &schema, &name) { table.ensure_user_writable()?; }
    drop(cat);
    check_writable(engine, session, &db)
}

/// Recusa gravação em banco fechado ou em READ_ONLY. O catálogo é a fonte: a cópia de `admin` só é carregada no primeiro lote.
pub(crate) fn check_writable(engine: &Engine, session: &SessionState, database: &str) -> CasResult<()> {
    check_database_open(engine, session, database, false)?;
    if engine.catalog.lock().unwrap().get_database(database).is_some_and(|db| db.is_read_only) {
        return Err(CasError::Sql { number: 3906, message: format!("Failed to update database \"{database}\" because the database is read-only.") });
    }
    Ok(())
}

/// O papel do nó no grupo de disponibilidade vale para os bancos de usuário; os de sistema seguem abertos.
pub(crate) fn check_group_access(session: &SessionState, database: &cassql_catalog::DatabaseMeta) -> CasResult<()> {
    match &session.user_databases_refused {
        Some((number, message)) if database.database_id > 4 => Err(CasError::Sql { number: *number, message: message.clone() }),
        _ => Ok(()),
    }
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
            Some(d) => {
                check_group_access(session, d)?;
                (d.name.clone(), d.state, d.user_access.clone())
            }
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
/// ponytail: reescrita so para view de UMA tabela sem DISTINCT/GROUP BY/TOP/JOIN; view sobre view da 208.
fn exec_view_dml(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    out: &mut ExecResult,
) -> CasResult<bool> {
    let (target, alias) = match stmt {
        Statement::Insert { table, .. } => (table.clone(), None),
        Statement::Update { ctes, target, from, .. } | Statement::Delete { ctes, target, from, .. } => {
            dml_target(engine, session, ctes, target, from)?
        }
        _ => return Ok(false),
    };
    let raw = target.name();
    if raw.starts_with('#') || raw.starts_with('@') {
        return Ok(false);
    }
    let (db, schema, vname, vdef) = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, &target);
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
    let quoted = |s: &str| s.replace(']', "]]");
    let sel_all = parse_sql(&format!("SELECT * FROM [{}].[{}].[{}]", quoted(&db), quoted(&schema), quoted(&vname)))?;
    let Some(Statement::Query(mut vq)) = sel_all.into_iter().next() else {
        return Ok(false);
    };
    let instead_of = engine.catalog.lock().unwrap().list_triggers_for_table(&db, &schema, &vname).iter()
        .any(|t| !t.is_disabled && t.timing == CatTriggerTiming::InsteadOf && t.events.contains(&event));
    // Quem só grava pode não ter SELECT na tabela de outro banco, e um erro do corpo citaria o valor de lá: ou as colunas saem
    // sem ler nada, ou vale a recusa.
    let probe = sec::in_module(engine, session, &db, "", |s| {
        let Some(Statement::Query(body)) = parse_sql(&vdef)?.into_iter().next() else { return Ok(None) };
        let denied = match sec::check_select_query(engine, s, &body) {
            Err(e) if !matches!(e, CasError::Sql { number: 229 | 230, .. }) => return Err(e),
            r => r,
        };
        // o gatilho INSTEAD OF usa também os tipos, que nas expressões vêm das linhas
        if denied.is_ok() && instead_of {
            return Ok(None);
        }
        match query::simple_view_columns(engine, s, &body)? {
            Some(rs) => Ok(Some(rs)),
            None => denied.map(|()| None),
        }
    })?;
    let probe = match probe {
        Some(rs) => rs,
        None => match execute_query_top(engine, session, &vq, &CteMap::new())? {
            QueryExecOutcome::ResultSet(rs) => rs,
            _ => return Ok(false),
        },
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
        queue: None,
        ledger: None,
        internal: false,
    };

    if instead_of {
        let (Statement::Insert { ctes, .. } | Statement::Update { ctes, .. } | Statement::Delete { ctes, .. }) = stmt else {
            return Ok(false);
        };
        let cte_map = eval_dml_ctes(engine, session, ctes)?;
        if let Statement::Update { from, .. } | Statement::Delete { from, .. } = stmt {
            let mut items = Vec::new();
            from_items(from, &mut items);
            if items.len() > 1 || (alias.is_none() && !from.is_empty()) {
                let (number, verb) = if event == CatTriggerEvent::Update { (414, "UPDATE") } else { (415, "DELETE") };
                return Err(CasError::Sql {
                    number,
                    message: format!("{verb} is not allowed because the statement updates view \"{schema}.{vname}\" which participates in a join and has an INSTEAD OF {verb} trigger."),
                });
            }
            if let (Some(_), SetExpr::Select(s)) = (&alias, &mut vq.body) {
                s.from = from.clone();
            }
        }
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
                if let Some(n) = names.iter().find(|n| !view_meta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n))) {
                    return Err(invalid_column(n));
                }
                let mut out_rows = Vec::new();
                for erow in rows {
                    let mut row = vec![SqlValue::Null; view_meta.columns.len()];
                    for (n, e) in names.iter().zip(erow) {
                        if let Some(i) = view_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n)) {
                            if !matches!(e, Expr::Default) {
                                row[i] = eval_expr(engine, session, e, &RowContext::empty(), &cte_map, None)?;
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
                let rs = match execute_query_top(engine, session, &vq, &cte_map)? {
                    QueryExecOutcome::ResultSet(rs) => rs,
                    _ => ResultSet::default(),
                };
                let bindings: Vec<ColumnBinding> = view_meta
                    .columns
                    .iter()
                    .map(|c| ColumnBinding { table_alias: alias.clone().or(Some(vname.clone())), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
                    .collect();
                let mut news = Vec::new();
                for old in &rs.rows {
                    let rctx = RowContext { columns: bindings.clone(), values: old.clone(), outer: None };
                    news.push(apply_update_assignments(
                        engine, session, &view_meta, old, &rctx, assignments, &cte_map,
                    )?);
                }
                let n = news.len();
                (news, rs.rows, n)
            }
            Statement::Delete { where_clause, .. } => {
                if let SetExpr::Select(s) = &mut vq.body {
                    s.where_clause = where_clause.clone();
                }
                let rs = match execute_query_top(engine, session, &vq, &cte_map)? {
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
    if !matches!(q.body, SetExpr::Select(_)) {
        return Ok(false);
    }
    let Some((sel, base)) = query::simple_view(&q) else {
        return Err(not_updatable(&vname));
    };
    // o nome vale no banco da view, não no da sessão
    let base = &ObjectName::from_parts(vec![
        base.database().unwrap_or(&db).to_string(), base.schema().unwrap_or("dbo").to_string(), base.name().to_string(),
    ]);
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
    // O WHERE da view é conferido no banco dela, mas o comando roda no da sessão: a tabela lida seria outra, de mesmo nome.
    if !matches!(stmt, Statement::Insert { .. }) && !db.eq_ignore_ascii_case(&session.current_db)
        && sel.where_clause.as_ref().is_some_and(|w| sec::names_objects(engine, session, w))
    {
        return Err(CasError::Sql {
            number: 40517,
            message: format!("View '{db}.{schema}.{vname}' has a subquery or a function in its WHERE clause: run this statement in database '{db}'."),
        });
    }
    let check_wh = if vdef.contains(VIEW_CHECK_MARK)
        && matches!(stmt, Statement::Insert { .. } | Statement::Update { .. })
    {
        sel.where_clause.clone()
    } else {
        None
    };
    let outside = matches!(stmt, Statement::Update { from, .. } | Statement::Delete { from, .. } if !from.is_empty()) && alias.is_none();
    let name = if outside { target.name() } else { &vname };
    let view = ViewTarget::new(engine, session, name, sel, base, &map)?;
    let named: Vec<&str> = match stmt {
        Statement::Insert { columns, .. } => columns.iter().map(String::as_str).collect(),
        Statement::Update { assignments, .. } => assignments.iter().map(|a| a.target.name()).filter(|n| !n.starts_with('@')).collect(),
        _ => Vec::new(),
    };
    if let Some(name) = named.into_iter().find(|n| !view.columns.iter().any(|(shown, _)| shown.eq_ignore_ascii_case(n))) {
        return Err(invalid_column(name));
    }
    // Colunas da view que o comando lê, para a conferência na tabela dela. Com FROM, vale a consulta inteira da view.
    let read = sec::view_columns_read(engine, session, stmt, &target, &vname)?;
    let mut on_base = stmt.clone();
    let mut in_from = false;
    match &mut on_base {
        Statement::Insert { table, columns, .. } => {
            *table = base.clone();
            *columns = if columns.is_empty() {
                probe.columns.iter().map(|c| to_base(&c.name)).collect()
            } else {
                columns.iter().map(|c| to_base(c)).collect()
            };
        }
        Statement::Update { target: to, from, .. } | Statement::Delete { target: to, from, .. } => {
            *to = base.clone();
            if let Some(alias) = &alias {
                in_from = true;
                view.replace_in(from, alias, &q, base);
            }
        }
        _ => return Ok(false),
    }
    if let Statement::Update { assignments, .. } = &mut on_base {
        assignments.iter_mut().for_each(|a| a.target = ObjectName::single(to_base(a.target.name())));
    }
    // A permissão na view e no resto do comando já foi conferida, no banco da sessão. Falta a da tabela, que a cadeia da view só
    // dispensa no banco dela: a gravação, e a leitura das colunas citadas e das do filtro.
    let mut only = on_base.clone();
    let read = read.iter().map(|c| Expr::Identifier(to_base(c)));
    match &mut only {
        Statement::Insert { ctes, output, source, .. } => {
            (*ctes, *source) = (Vec::new(), InsertSource::DefaultValues);
            let items: Vec<SelectItem> = read.map(|expr| SelectItem::Expr { expr, alias: None }).collect();
            *output = (!items.is_empty()).then(|| OutputClause { items, into_table: None, into_columns: Vec::new() });
        }
        Statement::Update { ctes, top, output, from, where_clause, .. } | Statement::Delete { ctes, top, output, from, where_clause, .. } => {
            (*ctes, *top, *output, *from) = (Vec::new(), None, None, Vec::new());
            *where_clause = read.chain(sel.where_clause.clone()).filter(|_| !in_from).reduce(|left, right| Expr::Binary {
                left: Box::new(left),
                op: cassql_sql_parser::BinOp::And,
                right: Box::new(right),
            });
        }
        _ => {}
    }
    if let Statement::Update { assignments, .. } = &mut only {
        assignments.iter_mut().for_each(|a| a.value = Expr::Default);
    }
    sec::in_module(engine, session, &db, "", |s| {
        sec::check_stmt(engine, s, &only)?;
        if in_from {
            sec::check_select_query(engine, s, &q)?;
        }
        check_wh.as_ref().map_or(Ok(()), |w| sec::check_expr_subqueries(engine, s, w))
    })?;
    let run = |session: &mut SessionState, out: &mut ExecResult| -> CasResult<bool> {
        let to = (base.clone(), alias.clone());
        match &on_base {
            Statement::Insert { ctes, columns, output, source, .. } => {
                exec_insert(engine, session, ctes, base, Some(&view), columns, output.as_ref(), source, out)?
            }
            Statement::Update { ctes, top, assignments, output, from, where_clause, .. } => exec_update(
                engine, session, ctes, top.as_ref(), to, Some(&view), assignments, output.as_ref(), from, where_clause.as_ref(), out,
            )?,
            Statement::Delete { ctes, top, output, from, where_clause, .. } => {
                exec_delete(engine, session, ctes, top.as_ref(), to, Some(&view), output.as_ref(), from, where_clause.as_ref(), out)?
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
            sec::in_module(engine, sess, &db, "", |s| check_view_option(engine, s, tid, mark, &base_obj, &vw, &vname))
        })?;
        Ok(true)
    } else {
        run(session, out)
    }
}

fn invalid_column(name: &str) -> CasError {
    CasError::Sql { number: 207, message: format!("Invalid column name '{name}'.") }
}

/// View pela qual um comando grava na tabela base. O comando só cita e só devolve as colunas dela, com os nomes dela.
struct ViewTarget {
    /// Nome dela no comando.
    name: String,
    /// Antes do nome das colunas da tabela base que o FROM leva além das da view. Sorteado a cada comando: quem escreve o comando
    /// não pode citá-las, e são colunas que a view talvez esconda.
    prefix: String,
    /// Nome na view e nome na tabela base.
    columns: Vec<(String, String)>,
    base_columns: Vec<String>,
    /// WHERE da view e o nome que a tabela tem nele.
    filter: Option<(String, Expr)>,
}

impl ViewTarget {
    fn new(
        engine: &Engine,
        session: &SessionState,
        name: &str,
        select: &cassql_sql_parser::Select,
        base: &ObjectName,
        map: &[(String, String)],
    ) -> CasResult<Self> {
        let base_columns: Vec<String> = dml_table(engine, session, base)?.columns.into_iter().map(|c| c.name).collect();
        let mut named = map.iter();
        let mut columns = Vec::new();
        for item in &select.projection {
            if matches!(item, SelectItem::Wildcard) {
                columns.extend(base_columns.iter().map(|c| (c.clone(), c.clone())));
            } else {
                columns.extend(named.next().cloned());
            }
        }
        let table = match select.from.first().map(|f| &f.relation) {
            Some(TableFactor::Table { alias: Some(a), .. }) => a.name.clone(),
            _ => base.name().to_string(),
        };
        let filter = select.where_clause.clone().map(|filter| (table, filter));
        Ok(Self { name: name.to_string(), prefix: format!("${}$", uuid::Uuid::new_v4().simple()), columns, base_columns, filter })
    }

    /// Colunas da view e a posição de cada uma na linha da tabela.
    fn shown(&self, meta: &TableMeta) -> Vec<(String, usize)> {
        self.columns.iter()
            .filter_map(|(name, base)| Some((name.clone(), meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(base))?)))
            .collect()
    }

    fn base_column(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// Troca a view de nome `alias` pela consulta dela mais todas as colunas da tabela base: a view pode esconder ou renomear a
    /// chave, e é por essas colunas que a linha gravada é achada.
    fn replace_in(&self, from: &mut [TableWithJoins], alias: &str, view: &cassql_sql_parser::Query, base: &ObjectName) {
        for twj in from {
            for item in std::iter::once(&mut twj.relation).chain(twj.joins.iter_mut().map(|j| &mut j.relation)) {
                if let TableFactor::NestedJoin(inner) = item {
                    self.replace_in(std::slice::from_mut(inner.as_mut()), alias, view, base);
                } else if exposed_name(item).is_some_and(|(name, _)| name.eq_ignore_ascii_case(alias)) {
                    let mut view = view.clone();
                    if let SetExpr::Select(select) = &mut view.body {
                        select.projection.extend(self.base_columns.iter().map(|c| SelectItem::Expr {
                            expr: Expr::Identifier(c.clone()),
                            alias: Some(self.base_column(c)),
                        }));
                        if let Some(TableFactor::Table { name, .. }) = select.from.first_mut().map(|f| &mut f.relation) {
                            *name = base.clone();
                        }
                    }
                    let alias = cassql_sql_parser::TableAlias { name: alias.to_string(), columns: Vec::new() };
                    *item = TableFactor::Derived { subquery: Box::new(view), alias: Some(alias) };
                }
            }
        }
    }
}

/// OUTPUT de INSERT, UPDATE e DELETE. Pela view, `inserted` e `deleted` têm só as colunas dela, com os nomes dela.
#[allow(clippy::too_many_arguments)]
fn emit_dml_output(
    engine: &Engine,
    session: &mut SessionState,
    output: &OutputClause,
    meta: &TableMeta,
    view: Option<&ViewTarget>,
    inserted: &[Vec<SqlValue>],
    deleted: &[Vec<SqlValue>],
    out: &mut ExecResult,
) -> CasResult<()> {
    let Some(view) = view else { return emit_output_clause(engine, session, output, meta, inserted, deleted, out) };
    let shown = view.shown(meta);
    let mut meta_of_view = meta.clone();
    meta_of_view.columns = shown.iter().map(|(name, i)| ColumnMeta { name: name.clone(), ..meta.columns[*i].clone() }).collect();
    let rows = |rows: &[Vec<SqlValue>]| -> Vec<Vec<SqlValue>> {
        rows.iter().map(|row| shown.iter().map(|(_, i)| row.get(*i).cloned().unwrap_or(SqlValue::Null)).collect()).collect()
    };
    emit_output_clause(engine, session, output, &meta_of_view, &rows(inserted), &rows(deleted), out)
}

/// RT2: WITH CHECK OPTION: cada linha gravada pelo DML (Insert/Update do undo log desde `mark`) deve
/// satisfazer o WHERE da view; senao erro 550 e o statement inteiro e desfeito.
fn check_view_option(
    engine: &Engine,
    session: &mut SessionState,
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
        .map(|c| ColumnBinding { table_alias: Some(meta.name.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
        .collect();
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
        if !eval_bool(engine, session, view_where, &ctx, &CteMap::new(), None)? {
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
        if let Err(e) = sec::in_module(engine, session, &trig.database, &trig.definition_sql, |s| {
            if trig.external.is_some() {
                clr::trigger(engine, s, &trig, meta, event, out)
            } else {
                let stmts = parse_sql(&preprocess_sql(&trig.body_sql))?;
                procedural::exec_statements(engine, s, &stmts, Some(&trig.body_sql), out).map(|_| ())
            }
        }) {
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
pub(crate) fn apply_alias_types(cat: &CatalogManager, db: &str, ast_cols: &[AstColumnDef], cols: &mut [ColumnMeta]) -> CasResult<()> {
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
    ledger::infer_computed(cat, db, &[], ast_cols, cols);
    Ok(())
}

/// Collation a gravar: vazia, a coluna de texto herda a do banco.
fn declared_collation(name: Option<&String>) -> String {
    name.filter(|n| !n.eq_ignore_ascii_case("database_default")).cloned().unwrap_or_default()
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
        col_meta.collation = declared_collation(c.constraints.iter().find_map(|cc| match cc {
            ColumnConstraint::Collate(name) => Some(name),
            _ => None,
        }));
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
            constraints.last_mut().unwrap().is_system_named = explicit_name.is_none();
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
            constraints.last_mut().unwrap().is_system_named = explicit_name.is_none();
        }
        ColumnConstraint::Identity { seed, increment } => {
            *identity = Some((*seed, *increment));
            *nullable = false;
        }
        ColumnConstraint::Default(expr) => {
            let sql = expr_to_sql(expr);
            // Sem nome, o catálogo cria a restrição com nome de sistema.
            if let Some(name) = explicit_name {
                constraints.push(ConstraintMeta::default_constraint(name, table_schema, table_name, col_name, sql.clone()));
            }
            *default_expr = Some(sql);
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
            constraints.last_mut().unwrap().is_system_named = explicit_name.is_none();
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
            constraints.last_mut().unwrap().is_system_named = explicit_name.is_none();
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
    let mut constraint = match tc {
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
    };
    constraint.is_system_named = match tc {
        TableConstraint::PrimaryKey { name, .. } | TableConstraint::Unique { name, .. }
        | TableConstraint::ForeignKey { name, .. } | TableConstraint::Check { name, .. }
        | TableConstraint::Default { name, .. } => name.is_none(),
    };
    constraint
}

pub fn build_temp_table_meta(
    name: &str,
    columns: &[AstColumnDef],
    constraints: &[TableConstraint],
    db: &str,
) -> TableMeta {
    let (mut cols, cons) = convert_column_defs("dbo", name, columns, constraints);
    for col in &mut cols {
        col.normalize_type_metadata(DEFAULT_COLLATION);
    }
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
        queue: None,
        ledger: None,
        internal: false,
    }
}

/// O ROLLBACK de quem criou a tabela apagaria as linhas que outra sessão confirmasse nela. Chave nova: a trava sai na hora.
pub(crate) fn lock_new_table(engine: &Engine, tid: TxnId, key: &str) -> CasResult<()> {
    if cassql_core::det::is_active() {
        return Ok(());
    }
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    lm.acquire(tid, LockResource::Table(key.to_string()), LockMode::Exclusive, 0).map(|_| ())
}

/// Tabela criada dentro de transação: trava e registro para a recuperação desfazê-la.
pub(crate) fn log_new_table(engine: &Engine, tid: TxnId, cat: &CatalogManager, meta: &TableMeta) -> CasResult<()> {
    lock_new_table(engine, tid, &meta.storage_key)?;
    let post_snap = cat.ddl_capture(&meta.database, &meta.schema, &meta.name);
    let wal_payload = encode_wal_ddl_payload(meta.storage_key.clone(), post_snap, Vec::new());
    let mut wal = engine.wal.lock().unwrap();
    wal.append(tid.0, WalRecordType::CreateTable { table: wal_payload })?;
    wal.flush()
}

fn exec_create_table(
    engine: &Engine,
    session: &mut SessionState,
    name: &ObjectName,
    columns: &[AstColumnDef],
    constraints: &[TableConstraint],
    options: Option<&cassql_sql_parser::LedgerOptions>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let raw_name = name.name();
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let defaults = cassql_sql_parser::LedgerOptions::default();
    let default_ledger = !session_object(name) && ledger::database_enabled(&engine.catalog.lock().unwrap(), &db);
    if default_ledger && options.is_some_and(|opt| opt.disabled) {
        return Err(ledger::error(37420, "LEDGER = OFF não é permitido em um banco Ledger."));
    }
    let options = options.filter(|opt| !opt.disabled).or(default_ledger.then_some(&defaults));
    if options.is_none() && columns.iter().any(|col| col.generated.is_some()) {
        ledger::local_only()?;
        return Err(ledger::error(37360, "Colunas GENERATED ALWAYS de Ledger requerem uma tabela Ledger."));
    }
    if name.parts.len() == 1 && raw_name.starts_with('#') {
        if options.is_some() { return Err(ledger::error(37378, "Ledger não é permitido em tempdb.")); }
        let key = raw_name.to_ascii_lowercase();
        if session.temp_tables.contains_key(&key) && (key.starts_with("##") || session.temp_owner(&key) == session.temp_state.scopes.len()) {
            // RT2: #temp duplicada na sessao => 2714
            return Err(CasError::Sql {
                number: 2714,
                message: format!("There is already an object named '{}' in the database.", raw_name),
            });
        }
        let mut meta = build_temp_table_meta(raw_name, columns, constraints, "tempdb");
        apply_alias_types(&engine.catalog.lock().unwrap(), &db, columns, &mut meta.columns)?;
        check_clr_defaults(engine, session, &db, &meta.columns)?;
        for ty in meta.columns.iter().filter_map(|col| col.clr_type.as_ref()) { clr::authorize_type(engine, session, ty)?; }
        validate_udt_keys(raw_name, &meta.columns, &meta.constraints)?;
        session.create_temp_table(key, meta, Vec::new());
        out.message = format!("Temp table '{}' created.", raw_name);
        return Ok(());
    }

    let schema = name.schema().unwrap_or("dbo").to_string();
    if options.is_some() {
        ledger::local_only()?;
        ledger::check_enable(engine, session, &db)?;
    }
    let (mut cols, cons) = convert_column_defs(&schema, raw_name, columns, constraints);
    if cassql_catalog::has_clr_types() && cols.iter().any(|col| col.default_expr.is_some()) {
        let mut default_types = cols.clone();
        apply_alias_types(&engine.catalog.lock().unwrap(), &db, columns, &mut default_types)?;
        check_clr_defaults(engine, session, &db, &default_types)?;
    }
    let table_name = (db.clone(), schema.clone(), raw_name.to_string());
    let mut pending_names = vec![table_name.clone()];
    pending_names.extend(cons.iter().filter(|c| !c.is_system_named).map(|c| (db.clone(), schema.clone(), c.name.clone())));
    ledger::reject_star_checksum(&cols)?;
    let parent_keys = |cat: &CatalogManager| cons.iter().filter_map(|constraint| match &constraint.kind {
        ConstraintKind::ForeignKey { ref_schema, ref_table, .. } => cat.storage_key_for(&db, ref_schema, ref_table),
        _ => None,
    }).collect::<BTreeSet<_>>();
    let (_locks, mut cat) = loop {
        let locks = lock_objects(engine, session, &pending_names, |_| Vec::new())?;
        let parents = if let Some(tid) = session.current_txn.or(locks.own).filter(|_| !cassql_core::det::is_active()) {
            let keys = parent_keys(&engine.catalog.lock().unwrap());
            let locked = keys.iter().try_for_each(|key| lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::Shared));
            if matches!(locked, Err(CasError::Sql { number: STALE_TABLE, .. })) { continue; }
            locked?;
            keys
        } else { BTreeSet::new() };
        if sec::permissions_outdated(engine, session) {
            sec::check_stmt(engine, session, &Statement::CreateTable { name: name.clone(), columns: columns.to_vec(), constraints: constraints.to_vec(), ledger: None })?;
        }
        if let Some(options) = options {
            ledger::check_create_schemas(engine, session, &db, &schema, options)?;
        }
        forget_permissions(engine, session.current_txn, std::slice::from_ref(&table_name))?;
        let cat = engine.catalog.lock().unwrap();
        if cassql_core::det::is_active() { break (locks, cat); }
        if !parent_keys(&cat).is_subset(&parents) { continue; }
        let planned = cat.prepare_table_constraints(&db, &schema, raw_name, &cols, cons.clone())?;
        let missing: Vec<_> = planned.iter().filter(|c| c.is_system_named && !pending_names.iter().any(|(_, _, n)| n.eq_ignore_ascii_case(&c.name)))
            .map(|c| (db.clone(), schema.clone(), c.name.clone())).collect();
        if missing.is_empty() { break (locks, cat); }
        drop(cat);
        drop(locks);
        pending_names.extend(missing);
    };
    let pre_snap = session
        .current_txn
        .map(|_| cat.ddl_capture(&db, &schema, raw_name));
    apply_alias_types(&cat, &db, columns, &mut cols)?; // CAT2
    for ty in cols.iter().filter_map(|col| col.clr_type.as_ref()) { clr::authorize_type_in(engine, session, &cat, ty)?; }
    validate_udt_keys(raw_name, &cols, &cons)?;
    validate_udt_fks(&cat, (&db, &schema, raw_name), &cols, &cons)?;
    if cassql_core::det::is_raft_sql_v3() && !cassql_core::det::is_raft_sql_v4_command() && options.is_some() {
        return alter_error(40510, "Use a definição própria de tabela Ledger neste banco Raft.".into());
    }
    if cassql_core::det::is_raft_sql_v3() {
        let constraints = cat.prepare_table_constraints(&db, &schema, raw_name, &cols, cons.clone())?;
        check_raft_definition(&cat, (&db, &schema, raw_name), &cols, &constraints)?;
        check_raft_clustered_count(constraints.iter().filter(|c| matches!(c.kind, ConstraintKind::PrimaryKey { is_clustered: true, .. }
            | ConstraintKind::Unique { is_clustered: true, .. })).count())?;
    }
    let ledger = if let Some(options) = options {
        if cat.get_database(&db).is_some_and(|db| db.is_system) {
            return Err(ledger::error(37378, "Ledger não é permitido em bancos de sistema."));
        }
        if options.append_only && options.system_versioning == Some(true) {
            return Err(ledger::error(37350, "SYSTEM_VERSIONING e APPEND_ONLY são incompatíveis."));
        }
        if !options.append_only && options.system_versioning == Some(false) {
            return Err(ledger::error(37349, "SYSTEM_VERSIONING = OFF exige APPEND_ONLY = ON."));
        }
        ledger::computed_types(&cat, &db, &schema, raw_name, columns, &mut cols)?;
        let ledger = ledger::prepare_columns(columns, &mut cols, options)?;
        ledger::validate_constraints(&cat, &db, &schema, raw_name, &cols, &cons, &ledger)?;
        cat.storage().ensure_new_format()?;
        Some(ledger)
    } else { None };
    let tid = session.current_txn;
    let raft = cassql_core::det::is_active();
    let undo = |snap| UndoEntry::Ddl { snaps: vec![snap], rows: Vec::new() };
    let meta = cat.create_table_with_undo(&db, &schema, raw_name, cols, cons, |key| {
        if let (Some(tid), Some(snap)) = (tid.filter(|_| !raft), pre_snap.as_ref()) {
            lock_new_table(engine, tid, key)?;
            let mut wal = engine.wal.lock().unwrap();
            wal.append(tid.0, WalRecordType::CreateTable {
                table: encode_wal_ddl_payload(key.to_string(), Vec::new(), Vec::new()),
            })?;
            wal.flush()?;
            drop(wal);
            engine.txn.lock().unwrap().record_undo(tid, undo(snap.clone()))?;
        }
        Ok(())
    })?;

    // Also create backing B-Tree indexes in StorageManager for any PK / UNIQUE indexes
    for idx in &meta.indexes {
        if cassql_core::det::is_raft_sql_v3() {
            let storage = meta.storage_index(idx).ok_or_else(|| CasError::Storage("Índice de restrição Raft inválido".into()))?;
            cat.storage().create_index(storage).map_err(raft_user_dml_error)?;
            continue;
        }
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
            let result = cat.storage().create_index(smeta);
            if ledger.is_some() { result?; }
        }
    }

    if let (Some(tid), Some(snap)) = (tid.filter(|_| raft), pre_snap) {
        log_new_table(engine, tid, &cat, &meta)?;
        engine.txn.lock().unwrap().record_undo(tid, undo(snap))?;
    }

    if let (Some(tid), Some(ledger), Some(options)) = (tid, ledger, options) {
        ledger::finish_create(engine, &mut cat, tid, meta, ledger, options)?;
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
    if actions.iter().any(|action| matches!(action, AlterTableAction::AddColumn { column: col, .. } if col.generated.is_some())) {
        ledger::local_only()?;
        return Err(ledger::error(37360, "Não é permitido adicionar coluna GENERATED ALWAYS de Ledger."));
    }
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let tbl_name = name.name();
    for action in actions {
        match action {
            AlterTableAction::AddColumn { column, .. } if cassql_catalog::has_clr_types() => {
                let defs = std::slice::from_ref(column);
                let (mut cols, _) = convert_column_defs(&schema, tbl_name, defs, &[]);
                if cols.iter().any(|col| col.default_expr.is_some()) {
                    apply_alias_types(&engine.catalog.lock().unwrap(), &db, defs, &mut cols)?;
                    check_clr_defaults(engine, session, &db, &cols)?;
                }
            }
            AlterTableAction::AddConstraint { constraint: TableConstraint::Default { for_column, expr, .. }, .. }
                if cassql_catalog::has_clr_types() => {
                    let column = |table: &TableMeta| table.columns.iter().find(|col| col.name.eq_ignore_ascii_case(for_column)).cloned();
                    let col = if name.parts.len() == 1 && tbl_name.starts_with('#') {
                        session.temp_tables.get(&tbl_name.to_ascii_lowercase()).and_then(|(table, _)| column(table))
                    } else {
                        engine.catalog.lock().unwrap().get_table_in_db(&db, &schema, tbl_name).and_then(column)
                    };
                    if let Some(mut col) = col {
                        col.default_expr = Some(expr_to_sql(expr));
                        check_clr_defaults(engine, session, &db, &[col])?;
                    }
                }
            AlterTableAction::Switch(target) => {
                let cat = engine.catalog.lock().unwrap();
                for object in [name, target] {
                    if cat.get_table_in_db(object.database().unwrap_or(&session.current_db), object.schema().unwrap_or("dbo"), object.name())
                        .is_some_and(|table| table.ledger.is_some()) {
                        ledger::local_only()?;
                        return Err(ledger::error(37382, "SWITCH não é permitido em tabelas Ledger ou históricos."));
                    }
                }
            }
            AlterTableAction::SetLedger => {
                ledger::local_only()?;
                return Err(ledger::error(37446, "Não é permitido alterar a propriedade LEDGER."));
            }
            AlterTableAction::SetSystemVersioning if engine.catalog.lock().unwrap().get_table_in_db(&db, &schema, tbl_name).is_some_and(|table| table.ledger.is_some()) => {
                return Err(ledger::error(37356, "Não é permitido alterar SYSTEM_VERSIONING em tabelas Ledger."));
            }
            _ => {}
        }
    }

    // `#temp` vive na sessão, não no catálogo: antes todo `ALTER TABLE #t` dava 208 (NEO5B r19).
    // ALTER COLUMN em #temp só muda a nulidade de coluna CLR; CHECK/NOCHECK e REBUILD seguem dando 208.
    let key = tbl_name.to_ascii_lowercase();
    if let Some((mut meta, mut rows)) = (name.parts.len() == 1 && tbl_name.starts_with('#'))
        .then(|| session.temp_tables.get(&key).cloned()).flatten()
    {
        for act in actions {
            match act {
                AlterTableAction::AddColumn { column: cdef, with_values } => {
                    let (mut cols, cons) = convert_column_defs("dbo", tbl_name, std::slice::from_ref(cdef), &[]);
                    ledger::infer_computed(&engine.catalog.lock().unwrap(), &db, &meta.columns, std::slice::from_ref(cdef), &mut cols);
                    let Some(mut col) = cols.into_iter().next() else { continue };
                    if let Some(AstDataType::Custom(name)) = &cdef.data_type {
                        let cat = engine.catalog.lock().unwrap();
                        if let Some(ty) = cat.find_user_type(&session.current_db, name.schema(), name.name()).filter(|ty| ty.clr.is_some()) {
                            col.apply_user_type(ty, false);
                        }
                    }
                    col.normalize_type_metadata(DEFAULT_COLLATION);
                    if meta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(&col.name)) {
                        return Err(CasError::Sql {
                            number: 2705,
                            message: format!("Column names in each table must be unique. Column name '{}' in table '{}' is specified more than once.", col.name, tbl_name),
                        });
                    }
                    if let Some(expr) = &col.computed_expr {
                        let bindings = update_clr_bindings(&meta, &meta.name);
                        for row in &mut rows {
                            ensure_not_interrupted(engine, session)?;
                            let ctx = RowContext { columns: bindings.clone(), values: row.clone(), outer: None };
                            let value = eval_sql_scalar_expr(engine, session, expr, &ctx)?;
                            row.push(ledger::computed_value(&col, value)?);
                        }
                        meta.columns.push(col);
                        meta.constraints.extend(cons);
                        continue;
                    }
                    // linhas existentes: o DEFAULT só entra em coluna NOT NULL (sem `WITH VALUES`, como no SQL Server)
                    let fill = match (&col.default_expr, col.nullable) {
                        (Some(d), _) if *with_values || !col.nullable => eval_sql_scalar_expr(engine, session, d, &RowContext::empty())?,
                        (None, false) if !rows.is_empty() => {
                            return Err(CasError::Sql {
                                number: 4901,
                                message: format!("ALTER TABLE only allows columns to be added that can contain nulls, or have a DEFAULT definition specified, or the column being added is an identity or timestamp column, or alternatively if none of the previous conditions are satisfied the table must be empty to allow addition of this last column. Column '{}' cannot be added to non-empty table '{}' because it does not satisfy these conditions.", col.name, tbl_name),
                            });
                        }
                        _ => SqlValue::Null,
                    };
                    let fill = if let Some(ty) = &col.clr_type { clr::coerce_udt(engine, session, ty, fill)? } else { fill };
                    if !col.nullable && fill.is_null() && !rows.is_empty() { return alter_error(515, format!("A coluna '{}' não aceita NULL.", col.name)); }
                    validate_udt_keys(tbl_name, std::slice::from_ref(&col), &cons)?;
                    meta.columns.push(col);
                    meta.constraints.extend(cons);
                    rows.iter_mut().for_each(|r| r.push(fill.clone()));
                }
                AlterTableAction::AlterColumn { name, data_type: AstDataType::Custom(ty), collation: None, nullable }
                    if meta.columns.iter().any(|col| col.name.eq_ignore_ascii_case(name) && col.clr_type.is_some()) => {
                    let index = meta.columns.iter().position(|col| col.name.eq_ignore_ascii_case(name)).unwrap();
                    let col = &mut meta.columns[index];
                    let Some(ty) = clr::find_udt(engine, &session.current_db, ty).filter(|ty| Some(ty) == col.clr_type.as_ref())
                        else { return Err(clr::udt_value_unavailable()) };
                    clr::authorize_type(engine, session, &ty)?;
                    let nullable = nullable.unwrap_or(true);
                    if nullable && col.is_pk { return alter_error(4922, format!("A chave primária '{}' não aceita NULL.", col.name)); }
                    if !nullable && rows.iter().any(|row| row.get(index).is_none_or(SqlValue::is_null)) {
                        return alter_error(515, format!("A coluna '{}' não aceita NULL.", col.name));
                    }
                    col.nullable = nullable;
                }
                AlterTableAction::AddConstraint { constraint, validate } => {
                    let mut con = convert_table_constraint("dbo", tbl_name, 0, constraint);
                    con.is_not_trusted = !validate && matches!(con.kind, ConstraintKind::Check { .. });
                    if (*validate && matches!(con.kind, ConstraintKind::Check { .. }))
                        || matches!(con.kind, ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. })
                    {
                        let mut checked = meta.clone();
                        checked.constraints = vec![con.clone()];
                        for (i, row) in rows.iter().enumerate() {
                            ensure_not_interrupted(engine, session)?;
                            validate_temp_row(engine, session, &checked, &rows[..i], row)
                                .map_err(|e| alter_constraint_error(e, &checked, &con))?;
                        }
                    }
                    // o INSERT lê o DEFAULT da coluna, não da constraint (como o catálogo faz em `add_constraint_in_db`)
                    if let ConstraintKind::Default { column, expr_sql } = &con.kind {
                        if let Some(c) = meta.columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(column)) {
                            c.default_expr = Some(expr_sql.clone());
                        }
                    }
                    meta.constraints.push(con);
                }
                AlterTableAction::DropColumn(cols) => {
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
                    meta.constraints.retain(|m| !cons.iter().any(|c| c.eq_ignore_ascii_case(&m.name)));
                }
                _ => {
                    return Err(CasError::Sql { number: 208, message: format!("Invalid object name '{}'.", tbl_name) });
                }
            }
        }
        session.remember_temp_table(&key);
        session.temp_tables.insert(key, (meta, rows));
        out.message = format!("Temp table '{}' altered.", tbl_name);
        return Ok(());
    }

    with_dml_txn(engine, session, |tid, sess| alter_table(engine, sess, tid, name, (&db, &schema, tbl_name), actions))?;
    out.message = format!("Table '{}' altered.", name.full_name());
    Ok(())
}

fn alter_error<T>(number: i32, message: String) -> CasResult<T> {
    Err(CasError::Sql { number, message })
}

fn check_clustered_column_ddl(table: &TableMeta, actions: &[AlterTableAction]) -> CasResult<()> {
    if let Some(index) = table.disabled_clustered_index().filter(|_| actions.iter().any(|action|
        matches!(action, AlterTableAction::AddColumn { .. } | AlterTableAction::AlterColumn { .. }))) {
        return alter_error(1974, format!("Cannot perform the specified operation on table '{}' because its clustered index '{}' is disabled.", table.name, index.name));
    }
    Ok(())
}

fn check_fk_enables(cat: &CatalogManager, table: &TableMeta, actions: &[AlterTableAction]) -> CasResult<()> {
    for action in actions {
        if let AlterTableAction::CheckConstraint { names, enable: true, .. } = action {
            for constraint in table.constraints.iter().filter(|c| names.is_empty() || names.iter().any(|name| c.name.eq_ignore_ascii_case(name))) {
                if let ConstraintKind::ForeignKey { ref_schema, ref_table, .. } = &constraint.kind {
                    if cat.get_table_in_db(&table.database, ref_schema, ref_table)
                        .and_then(|parent| foreign_key_index(parent, constraint)).is_some_and(|index| index.is_disabled) {
                        return alter_error(4916, "Could not enable or disable the constraint. See previous errors.".into());
                    }
                }
            }
        }
    }
    Ok(())
}

fn alter_constraint_error(error: CasError, table: &TableMeta, constraint: &ConstraintMeta) -> CasError {
    if !matches!(error, CasError::Sql { number: 547, .. }) {
        return error;
    }
    let (kind, schema, name) = match &constraint.kind {
        ConstraintKind::Check { .. } => ("CHECK", &table.schema, &table.name),
        ConstraintKind::ForeignKey { ref_schema, ref_table, .. } => ("FOREIGN KEY", ref_schema, ref_table),
        _ => return error,
    };
    CasError::Sql { number: 547, message: format!(
        "The ALTER TABLE statement conflicted with the {kind} constraint \"{}\". The conflict occurred in database \"{}\", table \"{schema}.{name}\".",
        constraint.name, table.database) }
}

/// O que uma ação faz com cada linha. `TableMeta` é a definição logo depois da ação.
enum AlterStep {
    Add(TableMeta, bool),
    Drop(usize),
    Convert(usize, TableMeta),
}

/// Calcula tudo sem publicar nada, grava as linhas novas em outra chave de armazenamento e troca a definição de uma vez. As
/// linhas antigas ficam intactas até o COMMIT: desfazer, no ROLLBACK ou depois de uma queda, é só voltar a definição.
/// ponytail: copia a tabela para a memória; regravar por lotes quando tabelas grandes pesarem.
fn alter_table(
    engine: &Engine,
    session: &mut SessionState,
    tid: TxnId,
    cited: &ObjectName,
    (db, schema, name): (&str, &str, &str),
    actions: &[AlterTableAction],
) -> CasResult<()> {
    let find = |cat: &CatalogManager| {
        cat.get_table_in_db(db, schema, name).cloned().ok_or_else(|| CasError::NotFound(format!("table '{schema}.{name}'")))
    };
    if engine.catalog.lock().unwrap().get_table_in_db(db, schema, name).is_some_and(|table| table.ledger.is_some()) {
        let names = [(db.to_owned(), schema.to_owned(), name.to_owned())];
        let _locks = lock_objects(engine, session, &names, |cat| cat.storage_key_for(db, schema, name).into_iter().collect())?;
        if sec::permissions_outdated(engine, session) {
            sec::check_stmt(engine, session, &Statement::AlterTable { name: cited.clone(), actions: actions.to_vec() })?;
        }
        let table = {
            let cat = engine.catalog.lock().unwrap();
            let table = find(&cat)?;
            if table.ledger.as_ref().is_some_and(|ledger| ledger.dropped && ledger.kind != cassql_catalog::LedgerType::History) {
                return Err(ledger::error(37427, format!("Objeto Ledger '{name}' removido.")));
            }
            if table.ledger.as_ref().is_some_and(|ledger| ledger.kind == cassql_catalog::LedgerType::History) {
                // O SQL Server aceita e não faz nada: o histórico não tem gatilho.
                if matches!(actions, [AlterTableAction::EnableTrigger { names, enable: false }] if names.is_empty()) {
                    return Ok(());
                }
                if actions.iter().any(|action| matches!(action, AlterTableAction::AddConstraint {
                    constraint: TableConstraint::PrimaryKey { .. } | TableConstraint::Unique { .. } | TableConstraint::Check { .. }, .. })) {
                    return Err(ledger::error(37375, format!("Não é permitido adicionar PRIMARY KEY, UNIQUE ou CHECK ao histórico Ledger '{name}'.")));
                }
                if actions.iter().any(|action| matches!(action, AlterTableAction::AddColumn { .. })) {
                    return Err(ledger::error(13550, format!("Não é permitido adicionar coluna ao histórico Ledger '{name}'.")));
                }
            }
            table.ensure_user_writable()?;
            check_clustered_column_ddl(&table, actions)?;
            table
        };
        if table.ledger.is_some() {
            ledger::local_only()?;
            return ledger::alter_table(engine, session, tid, table, actions);
        }
    }
    let by_row = actions.iter().any(|act| matches!(act, AlterTableAction::AddColumn { .. } | AlterTableAction::AlterColumn { .. }
        | AlterTableAction::DropColumn(_) | AlterTableAction::DropColumnIfExists(_)));
    let validates_rows = actions.iter().any(|act| matches!(act,
        AlterTableAction::AddConstraint { constraint: TableConstraint::PrimaryKey { .. } | TableConstraint::Unique { .. }, .. }
        | AlterTableAction::AddConstraint { constraint: TableConstraint::Check { .. } | TableConstraint::ForeignKey { .. }, validate: true }
        | AlterTableAction::CheckConstraint { validate: true, .. }));
    if !cassql_core::det::is_active() {
        let mut names = BTreeSet::new();
        for action in actions {
            match action {
                AlterTableAction::AddConstraint { constraint, .. } => {
                    let c = convert_table_constraint(schema, name, 0, constraint);
                    if !c.is_system_named { names.insert(c.name.to_ascii_lowercase()); }
                }
                AlterTableAction::AddColumn { column, .. } => {
                    let (_, constraints) = convert_column_defs(schema, name, std::slice::from_ref(column), &[]);
                    names.extend(constraints.into_iter().filter(|c| !c.is_system_named).map(|c| c.name.to_ascii_lowercase()));
                }
                AlterTableAction::DropConstraint(list) | AlterTableAction::DropConstraintIfExists(list) => {
                    names.extend(list.iter().map(|n| n.to_ascii_lowercase()));
                }
                _ => {}
            }
        }
        for constraint in names {
            lock_wait(engine, session, tid, LockResource::Object(format!("{db}.{schema}.{constraint}").to_lowercase()), LockMode::Exclusive)?;
        }
    }
    // Volta se a definição mudou durante a espera ou o cálculo: CREATE INDEX e outros DDL não travam a tabela.
    'replan: loop {
        let key = find(&engine.catalog.lock().unwrap())?.storage_key;
        match lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::Exclusive) {
            Err(CasError::Sql { number: STALE_TABLE, .. }) => continue,
            locked => locked?,
        }
        // Permissão retirada durante a espera: a volta acima já achou a trava e não passa pela conferência de `lock_wait`.
        if sec::permissions_outdated(engine, session) {
            sec::check_stmt(engine, session, &Statement::AlterTable { name: cited.clone(), actions: actions.to_vec() })?;
        }
        let (old, before, stored, planned) = {
            let mut cat = engine.catalog.lock().unwrap();
            let old = find(&cat)?;
            if old.storage_key != key {
                continue;
            }
            check_clustered_column_ddl(&old, actions)?;
            let before = cat.ddl_capture(db, schema, name);
            if let [AlterTableAction::EnableTrigger { names, enable }] = actions {
                let triggers = cat.list_triggers_for_table(db, schema, name);
                return with_catalog_undo(engine, Some(tid), &mut cat, |_| vec![before], |cat| {
                    triggers.iter().filter(|t| names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&t.name)))
                        .try_for_each(|t| cat.set_trigger_disabled(db, &t.schema, &t.name, !*enable))
                });
            }
            if let [AlterTableAction::Rebuild] = actions {
                return rebuild_table_indexes(engine, session, tid, &mut cat, old, before);
            }
            let stored = if by_row || validates_rows { cat.storage_ref().scan_rows(&old.storage_key)? } else { Vec::new() };
            let planned = cat.plan_table_change(&old, |cat| plan_alter(cat, &old, actions, !stored.is_empty()))?;
            if cassql_core::det::is_raft_sql_v3() {
                check_raft_clustered_count(planned.0.indexes.iter().filter(|index| index.is_clustered).count())?;
                check_raft_definition(&cat, (db, schema, name), &planned.0.columns, &planned.0.constraints)?;
            }
            (old, before, stored, planned)
        };
        let (mut meta, steps) = planned;
        validate_udt_fks(&engine.catalog.lock().unwrap(), (db, schema, name), &meta.columns, &meta.constraints)?;
        for step in &steps {
            let (column, table) = match step {
                AlterStep::Add(table, _) => (table.columns.last(), table),
                AlterStep::Convert(index, table) => (table.columns.get(*index), table),
                AlterStep::Drop(_) => continue,
            };
            if let Some(ty) = column.and_then(|column| column.clr_type.as_ref()) {
                if !ty.database.eq_ignore_ascii_case(&table.database) { return Err(clr::udt_value_unavailable()); }
                clr::authorize_type(engine, session, ty)?;
            }
        }
        let added: Vec<_> = meta.constraints.iter().filter(|c| old.constraints.iter().all(|o| o.object_id != c.object_id))
            .map(|c| (c.name.clone(), c.is_system_named)).collect();
        let mut names: BTreeSet<_> = added.iter().filter(|(_, generated)| *generated).map(|(name, _)| name.to_ascii_lowercase()).collect();
        if by_row {
            names.extend(old.constraints.iter().filter(|c| meta.constraints.iter().all(|n| n.object_id != c.object_id))
                .map(|c| c.name.to_ascii_lowercase()));
        }
        if !cassql_core::det::is_active() {
            for constraint_name in names {
                lock_wait(engine, session, tid, LockResource::Object(format!("{db}.{schema}.{constraint_name}").to_lowercase()), LockMode::Exclusive)?;
            }
        }
        if sec::permissions_outdated(engine, session) {
            sec::check_stmt(engine, session, &Statement::AlterTable { name: cited.clone(), actions: actions.to_vec() })?;
        }
        let mut rows = stored.iter().map(|row| serde_json::from_slice::<Vec<SqlValue>>(row)).collect::<Result<Vec<_>, _>>()?;
        if let Some(row) = rows.iter().find(|row| by_row && row.len() > old.columns.len()) {
            // Até a 0.2.0 o DROP COLUMN não regravava as linhas. Se a coluna era a última, os valores estão certos; se não era, estão
            // deslocados. Daqui não há como saber.
            return alter_error(4922, format!(
                "A tabela '{schema}.{name}' tem linhas com {} valores para {} colunas, deixadas por um DROP COLUMN de versão anterior. \
                 Compare os valores com a origem antes de qualquer mudança. Se estiverem certos, copie-os para uma tabela nova. Se estiverem na \
                 coluna errada, não copie nem altere: guarde a pasta de dados inteira.", row.len(), old.columns.len()));
        }
        // Linha mais curta: coluna acrescentada por versão anterior, que vale NULL.
        rows.iter_mut().for_each(|row| row.resize(old.columns.len(), SqlValue::Null));
        let rewrite = sec::in_table_db(session, &old, |s| apply_alter_steps(engine, s, &steps, &mut rows, &mut meta))?;
        check_new_keys(&old, &meta, &rows, session.collation)?;

        let mut to_check = meta.clone();
        to_check.constraints.retain(|c| {
            matches!(c.kind, ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. })
                && !c.is_disabled && !c.is_not_trusted
                && (old.constraints.iter().all(|o| o.object_id != c.object_id)
                    || actions.iter().any(|act| matches!(act, AlterTableAction::CheckConstraint { names, validate: true, .. }
                        if names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&c.name)))))
        });
        let mut parents = BTreeMap::new();
        for c in meta.constraints.iter().filter(|c| old.constraints.iter().all(|prior| prior.object_id != c.object_id)
            || to_check.constraints.iter().any(|checked| checked.object_id == c.object_id)
            || actions.iter().any(|action| matches!(action, AlterTableAction::CheckConstraint { names, enable: true, .. }
                if names.is_empty() || names.iter().any(|name| c.name.eq_ignore_ascii_case(name))))) {
            if let ConstraintKind::ForeignKey { ref_schema, ref_table, .. } = &c.kind {
                let key = engine.catalog.lock().unwrap().get_table_in_db(db, ref_schema, ref_table)
                    .filter(|table| !table.internal && table.queue.is_none())
                    .map(|t| t.storage_key.clone()).ok_or_else(|| CasError::Sql {
                        number: 547,
                        message: format!("FOREIGN KEY '{}' references missing table '{}.{}'.", c.name, ref_schema, ref_table),
                    })?;
                if key != old.storage_key {
                    parents.insert(key, (ref_schema, ref_table));
                }
            }
        }
        for key in parents.keys() {
            match lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::Shared) {
                Err(CasError::Sql { number: STALE_TABLE, .. }) => continue 'replan,
                locked => locked?,
            }
        }
        if sec::permissions_outdated(engine, session) {
            sec::check_stmt(engine, session, &Statement::AlterTable { name: cited.clone(), actions: actions.to_vec() })?;
        }
        for constraint in &to_check.constraints {
            let mut self_keys = None;
            if let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } = &constraint.kind {
                if rewrite && ref_schema.eq_ignore_ascii_case(schema) && ref_table.eq_ignore_ascii_case(name) {
                    let (_, indexes) = fk_columns(&to_check, columns, &to_check, ref_columns);
                    let mut keys = HashSet::new();
                    for row in &rows {
                        ensure_not_interrupted(engine, session)?;
                        keys.insert(perf_key_bytes(row, &indexes, session.collation));
                    }
                    self_keys = Some(keys);
                }
            }
            for row in &rows {
                ensure_not_interrupted(engine, session)?;
                check_row_constraint(engine, session, &to_check, row, constraint, self_keys.as_ref())
                    .map_err(|e| alter_constraint_error(e, &to_check, constraint))?;
            }
        }

        let mut cat = engine.catalog.lock().unwrap();
        if cat.ddl_capture(db, schema, name) != before || parents.iter().any(|(key, (schema, table))|
            cat.get_table_in_db(db, schema, table).is_none_or(|t| t.storage_key != *key)) {
            continue;
        }
        check_fk_enables(&cat, &meta, actions)?;
        for c in meta.constraints.iter().filter(|c| old.constraints.iter().all(|prior| prior.object_id != c.object_id)) {
            if let ConstraintKind::ForeignKey { ref_schema, ref_table, .. } = &c.kind {
                if cat.get_table_in_db(db, ref_schema, ref_table).and_then(|parent| foreign_key_index(parent, c))
                    .is_some_and(|index| index.is_disabled) {
                    return alter_error(1776, format!("Chave candidata habilitada não encontrada em '{ref_schema}.{ref_table}'."));
                }
            }
        }
        // Uma FK de outra tabela pode ter entrado enquanto o ALTER calculava o plano fora do catálogo.
        for constraint in old.constraints.iter().filter(|c| meta.constraints.iter().all(|n| n.object_id != c.object_id)) {
            check_drop_key(constraint, referencing_foreign_keys(&cat, (db, schema, name))
                .filter(|(source, ..)| source.object_id != old.object_id))?;
        }
        for (constraint, generated) in added {
            if cat.constraint_name_taken_elsewhere(db, schema, name, &constraint) {
                if generated {
                    continue 'replan;
                }
                return alter_error(2714, format!("There is already an object named '{constraint}' in the database."));
            }
        }
        if !rewrite {
            if meta == old {
                return Ok(());
            }
            if cassql_core::det::is_raft_sql_v3() && meta.indexes != old.indexes {
                for index in meta.indexes.iter().filter(|index| !old.indexes.contains(index)).filter_map(|index| meta.storage_index(index)) {
                    for row in &rows { check_raft_key_size(&index.column_indices, row)?; }
                }
            }
            return with_catalog_undo(engine, Some(tid), &mut cat, |_| vec![before], |cat| {
                if meta.indexes != old.indexes {
                    sync_indexes(cat, &meta)?;
                }
                cat.replace_table(meta)
            });
        }
        if let Some(warning) = cassql_admin::column_name_warning(&old, &cat.storage_ref().table_columns(&old.storage_key)?) {
            tracing::warn!("ALTER TABLE vai regravar as linhas, e o CHECKDB deixa de avisar: {warning}");
        }
        meta.storage_key = cat.next_storage_key(&meta);
        {
            let mut wal = engine.wal.lock().unwrap();
            let old_payload = encode_wal_ddl_payload(old.storage_key.clone(), before.clone(), Vec::new());
            wal.append(tid.0, WalRecordType::DropTable { table: old_payload })?;
            let new_payload = encode_wal_ddl_payload(meta.storage_key.clone(), Vec::new(), Vec::new());
            wal.append(tid.0, WalRecordType::CreateTable { table: new_payload })?;
            wal.flush()?;
        }
        {
            let txn = engine.txn.lock().unwrap();
            txn.record_undo(tid, UndoEntry::DropTable { schema: meta.storage_key.clone(), table: old.storage_key.clone(), definition_bytes: Vec::new() })?;
            txn.record_undo(tid, UndoEntry::Ddl { snaps: vec![before], rows: Vec::new() })?;
            // Chave nova, que ninguém mais viu: a trava sai na hora.
            txn.lock_manager().acquire(tid, LockResource::Table(meta.storage_key.clone()), LockMode::Exclusive, 0)?;
        }
        if let Err(error) = fill_table(&mut cat, &meta, &rows) {
            let cleanup = cat.storage().drop_table(&meta.storage_key);
            if cassql_core::det::is_raft_sql_v3() && !matches!(cleanup, Err(CasError::NotFound(_))) {
                cleanup.map_err(deterministic_dml_error)?;
            }
            return Err(error);
        }
        let drops = steps.iter().filter_map(|step| match step {
            AlterStep::Drop(index) => Some(*index),
            _ => None,
        });
        if let Err(error) = cat.replace_table_with_dropped_columns(meta.clone(), drops) {
            let cleanup = cat.storage().drop_table(&meta.storage_key);
            if cassql_core::det::is_raft_sql_v3() { cleanup.map_err(deterministic_dml_error)?; }
            return Err(error);
        }
        if !old.columns.iter().any(|col| col.is_identity) {
            if let Some(col) = meta.columns.iter().find(|col| col.is_identity && col.identity_has_generated) {
                cat.reseed_identity(db, schema, name, col.identity_current)?;
            }
        }
        let object = format!("{schema}.{name}");
        let only_in = |a: &TableMeta, b: &TableMeta| -> Vec<String> {
            a.columns.iter().map(|c| c.name.clone()).filter(|name| !b.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name))).collect()
        };
        // Da coluna que saiu, e a sobra de outra com o nome da que entrou.
        if engine.auth.has_permissions(db, PermClass::Object, &object) {
            log_permissions(engine, Some(tid), db, PermClass::Object, &object)?;
            for column in only_in(&old, &meta).iter().chain(&only_in(&meta, &old)) {
                engine.auth.change_column_permissions(db, &object, column, None)?;
            }
        }
        return Ok(());
    }
}

/// Os índices do armazenamento passam a ser os de `table`: sai o que ela não tem, e o que falta é criado com as linhas atuais.
pub(crate) fn sync_indexes(cat: &mut CatalogManager, table: &TableMeta) -> CasResult<()> {
    let mut missing: BTreeMap<String, StorageIndexMeta> =
        table.indexes.iter().filter_map(|idx| table.storage_index(idx)).map(|index| (index.name.clone(), index)).collect();
    let mut stored_indexes = cat.storage_ref().list_table_indexes(&table.storage_key);
    if cassql_core::det::is_raft_sql_v3() { stored_indexes.sort_by(|left, right| left.name.cmp(&right.name)); }
    for stored in stored_indexes {
        if missing.get(&stored.name).is_some_and(|index| index.same_definition(&stored)) {
            missing.remove(&stored.name);
        } else {
            cat.storage().drop_index(&stored.name)?;
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    missing.into_values().try_for_each(|index| cat.storage().create_index(index))?;
    cat.storage().rebuild_indexes_from_heap(Some(&BTreeSet::from([table.storage_key.clone()])))
}

/// Sem o valor repetido, que o SQL Server mostra: pode ser dado pessoal.
fn duplicate_key_error<T>(table: &TableMeta, index: &str) -> CasResult<T> {
    alter_error(1505, format!("The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name '{}.{}' and the index name '{index}'.",
        table.schema, table.name))
}

fn index_filter(table: &TableMeta, index: &IndexCatalogMeta) -> CasResult<IndexFilter> {
    let Some(sql) = index.filter_expr.as_deref() else { return Ok(IndexFilter::default()); };
    let parsed = parse_sql(&format!("SELECT {sql}"))?;
    if let [Statement::Query(query)] = parsed.as_slice() {
        if let SetExpr::Select(select) = &query.body {
            if let [SelectItem::Expr { expr, .. }] = select.projection.as_slice() {
                return IndexFilter::compile(table, expr);
            }
        }
    }
    alter_error(10609, format!("Filtro inválido no índice '{}'.", index.name))
}

fn check_index_keys(engine: &Engine, session: &SessionState, cat: &CatalogManager, table: &TableMeta,
    indexes: impl Iterator<Item = IndexCatalogMeta>,
) -> CasResult<()> {
    let mut keys = indexes.filter(|index| index.is_unique).map(|index| {
        let cols = index.columns.iter().map(|col| col.name.clone()).collect::<Vec<_>>();
        let cols = positions(table, &cols);
        let collations = if index.is_primary_key || index.is_unique_constraint { Vec::new() } else { index_collations(table, &cols) };
        Ok((index_filter(table, &index)?, cols, collations, index.name, HashSet::new()))
    }).collect::<CasResult<Vec<_>>>()?;
    if keys.is_empty() { return Ok(()); }
    cat.storage_ref().for_each_row(&table.storage_key, |_, raw| {
        ensure_not_interrupted(engine, session)?;
        let row = ledger::decode_row(table, raw)?;
        for (filter, cols, collations, name, seen) in &mut keys {
            if filter.includes(&row) && !seen.insert(perf_key_bytes_collated(&row, cols, session.collation, collations)) {
                return duplicate_key_error(table, name);
            }
        }
        Ok(())
    })
}

fn foreign_key_index<'a>(parent: &'a TableMeta, constraint: &ConstraintMeta) -> Option<&'a IndexCatalogMeta> {
    let ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. } = &constraint.kind else { return None };
    if ref_schema.eq_ignore_ascii_case(&parent.schema) && ref_table.eq_ignore_ascii_case(&parent.name) {
        return parent.referenced_index(ref_columns);
    }
    None
}

fn set_index_state(table: &mut TableMeta, name: Option<&str>, disabled: bool) {
    for index in table.indexes.iter_mut().filter(|index| name.is_none_or(|name| index.name.eq_ignore_ascii_case(name))) {
        index.is_disabled = disabled;
        if index.is_primary_key || index.is_unique_constraint {
            if let Some(constraint) = table.constraints.iter_mut().find(|constraint| constraint.name.eq_ignore_ascii_case(&index.name)) {
                constraint.is_disabled = disabled;
            }
        }
    }
}

fn rebuild_disabled_indexes(engine: &Engine, session: &SessionState, cat: &CatalogManager, table: &mut TableMeta,
    name: Option<&str>,
) -> CasResult<()> {
    check_index_keys(engine, session, cat, table, table.indexes.iter().filter(|index| index.is_disabled
        && name.is_none_or(|name| index.name.eq_ignore_ascii_case(name))).cloned())?;
    set_index_state(table, name, false);
    Ok(())
}

pub fn check_raft_definition(cat: &CatalogManager, (db, schema, table): (&str, &str, &str), columns: &[ColumnMeta], constraints: &[ConstraintMeta]) -> CasResult<()> {
    if columns.len() > 1024 { return alter_error(1702, "Tabela Raft excede o limite de 1024 colunas.".into()); }
    let column = |name: &str| columns.iter().find(|column| column.name.eq_ignore_ascii_case(name));
    let identities: Vec<_> = columns.iter().filter(|column| column.is_identity).collect();
    if identities.len() > 1 { return alter_error(2744, "Uma tabela pode ter apenas uma coluna IDENTITY.".into()); }
    if let [id] = identities.as_slice() {
        if id.nullable || id.identity_increment == 0 || !matches!(parse_sql_type_str(&id.type_name),
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Decimal { scale: 0, .. } | SqlType::Numeric { scale: 0, .. }) {
            return alter_error(2749, format!("Definição de IDENTITY inválida na coluna '{}'.", id.name));
        }
    }
    if constraints.iter().filter(|constraint| matches!(constraint.kind, ConstraintKind::PrimaryKey { .. })).count() > 1 {
        return alter_error(8110, "Uma tabela pode ter apenas uma chave primária.".into());
    }
    for constraint in constraints {
        match &constraint.kind {
            ConstraintKind::PrimaryKey { columns: keys, .. } | ConstraintKind::Unique { columns: keys, .. } => {
                let mut seen = HashSet::new();
                for key in keys {
                    let key = column(key).ok_or_else(|| CasError::Sql { number: 1911, message: format!("Coluna de chave '{key}' não existe.") })?;
                    if !seen.insert(key.name.to_ascii_lowercase()) || key.type_name.to_ascii_lowercase().contains("(max)") {
                        return alter_error(1919, format!("Coluna de chave '{}' inválida ou repetida.", key.name));
                    }
                }
            }
            ConstraintKind::Default { column: name, .. } if column(name).is_none_or(|col| col.is_identity) => {
                return alter_error(1752, format!("Coluna '{name}' inválida para DEFAULT."));
            }
            ConstraintKind::Check { expr_sql } => {
                if let Some(expr) = parse_sql(&format!("SELECT {expr_sql}"))?.into_iter().find_map(|stmt| {
                    let Statement::Query(query) = stmt else { return None; };
                    let SetExpr::Select(select) = query.body else { return None; };
                    match select.projection.into_iter().next()? { SelectItem::Expr { expr, .. } => Some(expr), _ => None }
                }) {
                    if let Some(missing) = sec::expr_columns(&expr).find(|name| column(name).is_none()) {
                        return alter_error(207, format!("Coluna inválida '{missing}' no CHECK."));
                    }
                }
            }
            ConstraintKind::ForeignKey { columns: local, ref_schema, ref_table, ref_columns, on_delete, on_update } => {
                if *on_delete != CatRefAction::NoAction || *on_update != CatRefAction::NoAction
                    || ref_schema.eq_ignore_ascii_case(schema) && ref_table.eq_ignore_ascii_case(table) {
                    return alter_error(40510, "Chave estrangeira autorreferente ou com ação referencial fora do subconjunto Raft.".into());
                }
                let parent = cat.get_table_in_db(db, ref_schema, ref_table).filter(|table| !table.internal && table.queue.is_none() && table.ledger.is_none())
                    .ok_or_else(|| CasError::Sql { number: 1767, message: format!("Tabela referenciada '{ref_schema}.{ref_table}' inválida.") })?;
                let index = parent.referenced_index(ref_columns).filter(|index| !index.is_disabled)
                    .ok_or_else(|| CasError::Sql { number: 1776, message: format!("Chave candidata não encontrada em '{ref_schema}.{ref_table}'.") })?;
                if local.len() != index.columns.len() || ref_columns.is_empty() && index.columns.len() != 1 {
                    return alter_error(40510, "Informe as colunas das chaves compostas referenciadas no Raft.".into());
                }
                let names: Vec<_> = if ref_columns.is_empty() { index.columns.iter().map(|column| column.name.as_str()).collect() }
                    else { ref_columns.iter().map(String::as_str).collect() };
                for (left, right) in local.iter().zip(names) {
                    let left = column(left).ok_or_else(|| CasError::Sql { number: 1769, message: format!("Coluna referenciadora '{left}' inválida.") })?;
                    if parent.columns.iter().find(|col| col.name.eq_ignore_ascii_case(right)).is_none_or(|right|
                        !left.type_name.eq_ignore_ascii_case(&right.type_name) || !matches!(parse_sql_type_str(&left.type_name),
                            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::UniqueIdentifier)) {
                        return alter_error(40510, "FK Raft exige tipos iguais de inteiro ou uniqueidentifier.".into());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn check_raft_clustered_count(count: usize) -> CasResult<()> {
    if count > 1 { return alter_error(1902, "Uma tabela pode ter apenas um índice clusterizado.".into()); }
    Ok(())
}

pub fn check_raft_index_columns<'a>(columns: &[ColumnMeta], keys: impl Iterator<Item = &'a str>, include: &[String]) -> CasResult<()> {
    let mut seen = HashSet::new();
    for (name, key) in keys.map(|name| (name, true)).chain(include.iter().map(|name| (name.as_str(), false))) {
        let found = columns.iter().find(|col| col.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| CasError::Sql { number: 1911, message: format!("Coluna de índice '{name}' não existe.") })?;
        if !seen.insert(name.to_ascii_lowercase()) || key && found.type_name.to_ascii_lowercase().contains("(max)") {
            return alter_error(1919, format!("Coluna de índice '{name}' inválida ou repetida."));
        }
    }
    Ok(())
}

fn rebuild_table_indexes(engine: &Engine, session: &SessionState, tid: TxnId, cat: &mut CatalogManager,
    mut table: TableMeta, before: Vec<u8>,
) -> CasResult<()> {
    if table.indexes.iter().any(|index| index.is_disabled) {
        rebuild_disabled_indexes(engine, session, cat, &mut table, None)?;
        let key = table.storage_key.clone();
        with_catalog_undo(engine, Some(tid), cat, |_| vec![before], |cat| {
            sync_indexes(cat, &table)?;
            cat.replace_table(table)
        })?;
        engine.perf_keys.lock().unwrap().retain(|_, keys| keys.table != key);
    }
    Ok(())
}

fn exec_alter_index(engine: &Engine, session: &SessionState, name: Option<&str>, object: &ObjectName, action: &str,
    out: &mut ExecResult,
) -> CasResult<()> {
    out.message = "Index altered.".into();
    if action == "STATISTICS" { return Ok(()); }
    if cassql_core::det::is_active() {
        return alter_error(40510, "ALTER INDEX não é suportado no cluster Raft.".into());
    }
    if session_object(object) {
        return alter_error(40517, "ALTER INDEX não é suportado em tabelas temporárias.".into());
    }
    let db = object.database().unwrap_or(&session.current_db);
    let schema = object.schema().unwrap_or("dbo");
    let mut cat = engine.catalog.lock().unwrap();
    let table = cat.get_table_in_db(db, schema, object.name()).cloned().ok_or_else(|| CasError::Sql {
        number: 1088, message: format!("Cannot find the object \"{}\" because it does not exist or you do not have permissions.", object.full_name()),
    })?;
    let index = name.map(|name| table.indexes.iter().find(|index| index.name.eq_ignore_ascii_case(name)).ok_or_else(|| CasError::Sql {
        number: 2727, message: format!("Cannot find index '{name}'."),
    })).transpose()?;
    if let Some(index) = index {
        if index.is_disabled && matches!(action, "REORGANIZE" | "SET") {
            return alter_error(1973, format!("Cannot perform the specified operation on disabled index '{}' on table '{}'.", index.name, object.full_name()));
        }
        if action == "REBUILD" && !index.is_clustered && table.disabled_clustered_index().is_some() {
            return alter_error(1987, format!("Cannot alter nonclustered index '{}' on table '{}' because its clustered index is disabled.", index.name, object.full_name()));
        }
    }
    let mut changed = table.clone();
    let mut children = Vec::new();
    let mut warnings = Vec::new();
    match action {
        "DISABLE" => {
            let clustered = index.map_or_else(|| table.indexes.iter().any(|idx| idx.is_clustered), |idx| idx.is_clustered);
            set_index_state(&mut changed, name.filter(|_| !clustered), true);
            if changed != table {
                let child_keys = |cat: &CatalogManager| cat.tables_in_db(db).filter(|child| child.object_id != table.object_id
                    && child.constraints.iter().any(|c| foreign_key_index(&changed, c).is_some_and(|idx| idx.is_disabled)))
                    .map(|child| child.storage_key.clone()).collect::<BTreeSet<_>>();
                let tid = session.current_txn.expect("ALTER INDEX DISABLE usa transação");
                let mut locked = BTreeSet::new();
                loop {
                    let keys = child_keys(&cat);
                    if keys.is_subset(&locked) {
                        children.extend(keys.iter().filter_map(|key| cat.find_table_by_storage_key(key)).filter_map(|child| {
                            let mut next = child.clone();
                            disable_foreign_keys(&changed, &mut next, &mut warnings);
                            (next.constraints != child.constraints).then_some(next)
                        }));
                        break;
                    }
                    drop(cat);
                    for key in keys.difference(&locked) {
                        match lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::Exclusive) {
                            Err(CasError::Sql { number: STALE_TABLE, .. }) => return alter_error(1222, "A tabela dependente mudou durante ALTER INDEX. Repita o comando.".into()),
                            result => result?,
                        }
                    }
                    if sec::permissions_outdated(engine, session) {
                        sec::check_stmt(engine, session, &Statement::AlterIndex { name: name.map(str::to_owned), table: object.clone(), action: action.into() })?;
                    }
                    locked.extend(keys);
                    cat = engine.catalog.lock().unwrap();
                }
                let mut own = changed.clone();
                disable_foreign_keys(&changed, &mut own, &mut warnings);
                changed = own;
                if clustered {
                    warnings.extend(table.indexes.iter().filter(|index| !index.is_clustered && !index.is_disabled).map(|index| format!(
                        "Warning: Index '{}' on table '{}' was disabled as a result of disabling the clustered index on the table.", index.name, table.name)));
                }
            }
        }
        "REBUILD" => rebuild_disabled_indexes(engine, session, &cat, &mut changed, name)?,
        "REORGANIZE" => {},
        _ => return Ok(()),
    }
    if changed != table {
        let capture = |cat: &CatalogManager| std::iter::once(&changed).chain(&children)
            .map(|table| cat.ddl_capture(db, &table.schema, &table.name)).collect();
        with_catalog_undo(engine, session.current_txn, &mut cat, capture, |cat| {
            cat.replace_table(changed.clone())?;
            for child in children.iter().cloned() { cat.replace_table(child)?; }
            sync_indexes(cat, &changed)
        })?;
        drop(cat);
        engine.perf_keys.lock().unwrap().retain(|_, keys| keys.table != table.storage_key);
        for warning in warnings { out.push_info(warning); }
    } else if matches!(action, "REBUILD" | "REORGANIZE") {
        // ponytail: a reconstrução refaz as B-Trees habilitadas da tabela; não compacta páginas.
        cat.storage().rebuild_indexes_from_heap(Some(&BTreeSet::from([table.storage_key])))?;
    }
    Ok(())
}

fn disable_foreign_keys(parent: &TableMeta, child: &mut TableMeta, warnings: &mut Vec<String>) {
    for constraint in child.constraints.iter_mut().filter(|c| !c.is_disabled || !c.is_not_trusted) {
        if let Some(index) = foreign_key_index(parent, constraint).filter(|index| index.is_disabled) {
            constraint.is_disabled = true;
            constraint.is_not_trusted = true;
            warnings.push(format!("Warning: Foreign key '{}' on table '{}' referencing table '{}' was disabled as a result of disabling the index '{}'.",
                constraint.name, child.name, parent.name, index.name));
        }
    }
}

/// PRIMARY KEY e UNIQUE que `after` ganhou valem também para as linhas que já existem, comparadas como no INSERT.
fn check_new_keys(before: &TableMeta, after: &TableMeta, rows: &[Vec<SqlValue>], collation: Collation) -> CasResult<()> {
    validate_udt_keys(&after.name, &after.columns, &after.constraints)?;
    for c in after.constraints.iter().filter(|c| before.constraints.iter().all(|o| o.object_id != c.object_id)) {
        let (ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. }) = &c.kind else { continue };
        let cols = positions(after, columns);
        if cols.len() != columns.len() {
            return alter_error(1911, format!("A column of constraint '{}' does not exist in the target table '{}.{}'.", c.name, after.schema, after.name));
        }
        if before.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(&c.name)) {
            return alter_error(1913, format!("The operation failed because an index or statistics with name '{}' already exists on table '{}.{}'.", c.name, after.schema, after.name));
        }
        let mut seen = HashSet::new();
        let collations = index_collations(after, &cols);
        if cassql_core::det::is_raft_sql_v3() && matches!(c.kind, ConstraintKind::PrimaryKey { .. })
            && rows.iter().any(|row| cols.iter().any(|&pos| row.get(pos).is_none_or(SqlValue::is_null))) {
            return alter_error(8111, format!("A chave primária '{}' tem coluna com valor NULL.", c.name));
        }
        if !rows.iter().all(|row| seen.insert(perf_key_bytes_collated(row, &cols, collation, &collations))) {
            return duplicate_key_error(after, &c.name);
        }
    }
    Ok(())
}

fn referencing_foreign_keys<'a>(cat: &'a CatalogManager, (db, schema, name): (&'a str, &'a str, &'a str))
    -> impl Iterator<Item = (&'a TableMeta, &'a ConstraintMeta, &'a [String])>
{
    cat.tables_in_db(db).filter(|t| !t.ledger.as_ref().is_some_and(|l| l.dropped)).flat_map(move |table| {
        table.constraints.iter().filter_map(move |fk| match &fk.kind {
            ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. }
                if ref_schema.eq_ignore_ascii_case(schema) && ref_table.eq_ignore_ascii_case(name) => Some((table, fk, ref_columns.as_slice())),
            _ => None,
        })
    })
}

fn check_drop_key<'a>(constraint: &ConstraintMeta, references: impl Iterator<Item = (&'a TableMeta, &'a ConstraintMeta, &'a [String])>) -> CasResult<()> {
    let (ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. }) = &constraint.kind else { return Ok(()) };
    let primary = matches!(constraint.kind, ConstraintKind::PrimaryKey { .. });
    let mut matches = references.filter(|(_, _, ref_columns)| primary && ref_columns.is_empty()
        || ref_columns.len() == columns.len() && ref_columns.iter().all(|a| columns.iter().any(|b| a.eq_ignore_ascii_case(b))));
    let first = if cassql_core::det::is_raft_sql_v3() { matches.min_by_key(|(table, fk, _)| (table.object_id, fk.object_id)) } else { matches.next() };
    if let Some((table, fk, _)) = first {
        return alter_error(3725, format!("The constraint '{}' is being referenced by table '{}', foreign key constraint '{}'.", constraint.name, table.name, fk.name));
    }
    Ok(())
}

fn drop_table_constraint(cat: &mut CatalogManager, (db, schema, name): (&str, &str, &str), constraint: &str, if_exists: bool) -> CasResult<()> {
    let table = cat.get_table_in_db(db, schema, name).unwrap();
    if let Some(found) = table.constraints.iter().find(|c| c.name.eq_ignore_ascii_case(constraint)) {
        check_drop_key(found, referencing_foreign_keys(cat, (db, schema, name)))?;
    } else if if_exists {
        return Ok(());
    }
    cat.drop_constraint_in_db(db, schema, name, constraint)
}

/// Aplica as ações à definição, em `plan_table_change`, e diz o que cada uma faz com as linhas.
fn plan_alter(
    cat: &mut CatalogManager,
    table: &TableMeta,
    actions: &[AlterTableAction],
    has_rows: bool,
) -> CasResult<(TableMeta, Vec<AlterStep>)> {
    let (db, schema, name) = (table.database.as_str(), table.schema.as_str(), table.name.as_str());
    let current = |cat: &CatalogManager| cat.get_table_in_db(db, schema, name).cloned().unwrap();
    let mut steps = Vec::new();
    for act in actions {
        match act {
            AlterTableAction::AddColumn { column: cdef, with_values } => {
                    let (mut cols, cons) = convert_column_defs(schema, name, std::slice::from_ref(cdef), &[]);
                ledger::reject_star_checksum(&cols)?;
                apply_alias_types(cat, db, std::slice::from_ref(cdef), &mut cols)?; // CAT2
                ledger::infer_computed(cat, db, &current(cat).columns, std::slice::from_ref(cdef), &mut cols);
                let Some(mut col) = cols.into_iter().next() else { continue };
                if col.is_identity && current(cat).columns.iter().any(|c| c.is_identity) {
                    return alter_error(2744, format!("Multiple identity columns specified for table '{name}'. Only one identity column per table is allowed."));
                }
                if has_rows && !col.nullable && !col.is_identity && col.default_expr.is_none() && col.computed_expr.is_none() {
                    return alter_error(4901, format!("ALTER TABLE only allows columns to be added that can contain nulls, or have a DEFAULT definition specified, or the column being added is an identity or timestamp column, or alternatively if none of the previous conditions are satisfied the table must be empty to allow addition of this column. Column '{}' cannot be added to non-empty table '{name}' because it does not satisfy these conditions.", col.name));
                }
                if cons.iter().any(|c| matches!(c.kind, ConstraintKind::Default { .. })) {
                    // O default nomeado entra logo abaixo, como restrição; aqui ganharia outro nome.
                    col.default_expr = None;
                }
                cat.alter_table_add_column_in_db(db, schema, name, col)?;
                for con in cons {
                    cat.add_constraint_in_db(db, schema, name, con)?;
                }
                steps.push(AlterStep::Add(current(cat), *with_values));
            }
            AlterTableAction::AlterColumn { name: cname, data_type, collation, nullable } => {
                let meta = current(cat);
                let Some(index) = meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(cname)) else {
                    return alter_error(4924, format!("ALTER TABLE ALTER COLUMN failed because column '{cname}' does not exist in table '{name}'."));
                };
                if meta.columns[index].computed_expr.is_some() {
                    return alter_error(4928, format!("Cannot alter column '{cname}' because it is 'COMPUTED'."));
                }
                let ast = AstColumnDef { name: cname.clone(), data_type: Some(data_type.clone()), computed: None, constraints: Vec::new(), generated: None };
                let mut col = ColumnMeta::new(cname, data_type_to_string(data_type), nullable.unwrap_or(true), false);
                col.collation = declared_collation(collation.as_ref());
                apply_alias_types(cat, db, &[ast], std::slice::from_mut(&mut col))?;
                col.normalize_type_metadata(&cat.get_database(db).map_or(DEFAULT_COLLATION.to_string(), |d| d.collation_name.clone()));
                let old = &meta.columns[index];
                if col.clr_type != old.clr_type || (col.clr_type.is_some() && collation.is_some()) {
                    return Err(clr::udt_value_unavailable());
                }
                if old.is_pk && col.nullable {
                    return alter_error(4922, format!("ALTER TABLE ALTER COLUMN {cname} failed because one or more objects access this column."));
                }
                check_alter_column(cat, &meta, old, &col)?;
                cat.alter_table_alter_column_in_db(db, schema, name, col)?;
                steps.push(AlterStep::Convert(index, current(cat)));
            }
            AlterTableAction::DropColumn(cols) | AlterTableAction::DropColumnIfExists(cols) => {
                for cname in cols {
                    let meta = current(cat);
                    let Some(index) = meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(cname)) else {
                        if matches!(act, AlterTableAction::DropColumnIfExists(_)) {
                            continue;
                        }
                        return alter_error(4924, format!("ALTER TABLE DROP COLUMN failed because column '{cname}' does not exist in table '{name}'."));
                    };
                    if column_in_use(cat, &meta, cname, None).is_some() {
                        return alter_error(4922, format!("ALTER TABLE DROP COLUMN {cname} failed because one or more objects access this column."));
                    }
                    if meta.columns.len() == 1 {
                        return alter_error(4923, format!("ALTER TABLE DROP COLUMN failed because '{cname}' is the only data column in table '{name}'. A table must have at least one data column."));
                    }
                    cat.alter_table_drop_column_in_db(db, schema, name, cname)?;
                    steps.push(AlterStep::Drop(index));
                }
            }
            AlterTableAction::AddConstraint { constraint, validate } => {
                let mut constraint = convert_table_constraint(schema, name, 0, constraint);
                constraint.is_not_trusted = !validate && matches!(constraint.kind, ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. });
                cat.add_constraint_in_db(db, schema, name, constraint)?;
            }
            AlterTableAction::DropConstraint(cons) | AlterTableAction::DropConstraintIfExists(cons) => {
                for c in cons {
                    drop_table_constraint(cat, (db, schema, name), c, matches!(act, AlterTableAction::DropConstraintIfExists(_)))?;
                }
            }
            AlterTableAction::CheckConstraint { names, enable, validate } => {
                let mut table = current(cat);
                let eligible = |c: &ConstraintMeta| matches!(c.kind, ConstraintKind::ForeignKey { .. } | ConstraintKind::Check { .. });
                if let Some(n) = names.iter().find(|n| !table.constraints.iter().any(|c| eligible(c) && c.name.eq_ignore_ascii_case(n))) {
                    return alter_error(4917, format!("Constraint '{n}' does not exist."));
                }
                if *enable {
                    check_fk_enables(cat, &table, std::slice::from_ref(act))?;
                }
                for c in table.constraints.iter_mut().filter(|c| eligible(c) && (names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&c.name)))) {
                    c.is_disabled = !enable;
                    if !enable || *validate {
                        c.is_not_trusted = !validate;
                    }
                }
                cat.replace_table(table)?;
            }
            // ENABLE/DISABLE TRIGGER e REBUILD vêm sozinhos e já foram tratados.
            AlterTableAction::EnableTrigger { .. } | AlterTableAction::Rebuild | AlterTableAction::Switch(_)
            | AlterTableAction::SetSystemVersioning | AlterTableAction::SetLedger | AlterTableAction::SetOptions => {}
        }
    }
    Ok((current(cat), steps))
}

/// O que o ALTER COLUMN muda, no que pesa para quem depende da coluna.
struct ColumnChange {
    /// Outro tipo, tamanho ou collation.
    retyped: bool,
    /// `varchar`, `nvarchar` ou `varbinary` que só cresceu, sem chegar a `max`: o CHECK aceita.
    grown: bool,
    /// Outro tipo base: o DEFAULT recusa.
    base: bool,
    /// PRIMARY KEY, UNIQUE e índice recusam.
    key: bool,
}

/// Regras medidas no SQL Server 2025.
fn check_alter_column(cat: &CatalogManager, meta: &TableMeta, old: &ColumnMeta, new: &ColumnMeta) -> CasResult<()> {
    let base = |ty: &str| ty.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
    let other_base = base(&old.type_name) != base(&new.type_name);
    let recollated = cassql_catalog::is_character_type(&new.type_name) && !new.collation.eq_ignore_ascii_case(&old.collation);
    let variable = !other_base && matches!(base(&old.type_name).as_str(), "varchar" | "nvarchar" | "varbinary");
    let to_max = variable && new.max_length == -1 && old.max_length != -1;
    let shrunk = variable && new.max_length != -1 && (old.max_length == -1 || new.max_length < old.max_length);
    let mut change = ColumnChange {
        retyped: recollated || !new.type_name.eq_ignore_ascii_case(&old.type_name),
        grown: variable && !recollated && !to_max && !shrunk,
        base: other_base,
        key: false,
    };
    change.key = change.retyped && !change.grown || old.nullable && !new.nullable;
    match column_in_use(cat, meta, &old.name, Some(&change)) {
        Some(object) => alter_error(4922, format!(
            "ALTER TABLE ALTER COLUMN {} failed because one or more objects access this column. The object '{object}' is dependent on it.", new.name)),
        None => Ok(()),
    }
}

/// Objeto que impede mexer na coluna; sem `change` é o DROP COLUMN. Coluna calculada e filtro de índice impedem sempre.
fn column_in_use(cat: &CatalogManager, meta: &TableMeta, column: &str, change: Option<&ColumnChange>) -> Option<String> {
    let named = |list: &[String]| list.iter().any(|n| n.eq_ignore_ascii_case(column));
    // Pelo texto de cada palavra: um nome de função igual ao da coluna também conta.
    let mentions = |sql: &str| tokenize_spanned(sql).is_ok_and(|toks| toks.iter().any(|t| {
        sql.get(t.span.offset..t.span.offset + t.span.len)
            .is_some_and(|word| word.trim_matches(['[', ']', '"']).eq_ignore_ascii_case(column))
    }));
    let key = change.is_none_or(|c| c.key);
    let retyped = change.is_none_or(|c| c.retyped);
    let constraint = meta.constraints.iter().find(|c| match &c.kind {
        ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => key && named(columns),
        ConstraintKind::ForeignKey { columns, .. } => retyped && named(columns),
        ConstraintKind::Check { expr_sql } => retyped && !change.is_some_and(|c| c.grown) && mentions(expr_sql),
        ConstraintKind::Default { column: target, .. } => change.is_some_and(|c| c.base) && target.eq_ignore_ascii_case(column),
    }).map(|c| c.name.clone());
    constraint
        .or_else(|| meta.columns.iter()
            .find(|c| c.computed_expr.as_deref().is_some_and(mentions) && !c.name.eq_ignore_ascii_case(column))
            .map(|c| c.name.clone()))
        .or_else(|| meta.indexes.iter()
            .find(|i| i.filter_expr.as_deref().is_some_and(mentions)
                || key
                    && (named(&i.include_columns) || i.columns.iter().any(|c| c.name.eq_ignore_ascii_case(column))))
            .map(|i| i.name.clone()))
        .or_else(|| cat.tables_in_db(&meta.database).flat_map(|t| &t.constraints).find(|c| retyped && match &c.kind {
            ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. } => {
                ref_schema.eq_ignore_ascii_case(&meta.schema) && ref_table.eq_ignore_ascii_case(&meta.name)
                    && if ref_columns.is_empty() {
                        meta.columns.iter().any(|c| c.is_pk && c.name.eq_ignore_ascii_case(column))
                    } else {
                        named(ref_columns)
                    }
            }
            _ => false,
        }).map(|c| c.name.clone()))
}

/// Leva as linhas ao formato novo e devolve se alguma mudou. `meta` recebe o contador da coluna IDENTITY criada.
fn apply_alter_steps(
    engine: &Engine,
    session: &mut SessionState,
    steps: &[AlterStep],
    rows: &mut [Vec<SqlValue>],
    meta: &mut TableMeta,
) -> CasResult<bool> {
    let mut rewrite = false;
    for step in steps {
        let (index, after) = match step {
            AlterStep::Drop(index) => {
                rows.iter_mut().for_each(|row| { row.remove(*index); });
                rewrite = true;
                continue;
            }
            AlterStep::Add(after, _) => (after.columns.len() - 1, after),
            AlterStep::Convert(index, after) => (*index, after),
        };
        let adding = matches!(step, AlterStep::Add(..));
        rewrite |= adding;
        let col = &after.columns[index];
        let ty = parse_sql_type_str(&col.type_name);
        let bindings: Vec<ColumnBinding> = after.columns.iter()
            .map(|c| ColumnBinding { table_alias: Some(after.name.clone()), column_name: c.name.clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new), })
            .collect();
        let mut next_id = Some(col.identity_seed);
        let mut fill = None;
        for row in rows.iter_mut() {
            if adding {
                row.push(SqlValue::Null);
            }
            let value = if !adding {
                row[index].clone()
            } else if let Some(expr) = &col.computed_expr {
                let ctx = RowContext { columns: bindings.clone(), values: row.clone(), outer: None };
                row[index] = ledger::computed_value(col, eval_sql_scalar_expr(engine, session, expr, &ctx)?)?;
                continue;
            } else if col.is_identity {
                let Some(id) = next_id else {
                    return alter_error(8115, "Arithmetic overflow error converting IDENTITY to data type.".into());
                };
                next_id = id.checked_add(col.identity_increment);
                if let Some(c) = meta.columns.iter_mut().find(|c| c.is_identity) {
                    c.identity_current = id;
                    c.identity_has_generated = true;
                }
                SqlValue::I64(id)
            } else if fills_rowversion(col) {
                next_rowversion()
            } else {
                // Sem WITH VALUES, a coluna anulável começa em NULL mesmo com DEFAULT, como no SQL Server.
                match col.default_expr.as_deref().filter(|_| !col.nullable || matches!(step, AlterStep::Add(_, true))) {
                    Some(default) if cassql_core::det::is_raft_sql_v4_command() => {
                        if fill.is_none() { fill = Some(eval_sql_scalar_expr(engine, session, default, &RowContext::empty())?); }
                        fill.as_ref().unwrap().clone()
                    }
                    Some(default) => eval_sql_scalar_expr(engine, session, default, &RowContext::empty())?,
                    None => SqlValue::Null,
                }
            };
            let value = if let Some(udt) = &col.clr_type {
                if adding { clr::coerce_udt(engine, session, udt, value)? } else { value }
            } else { value };
            if value.is_null() {
                if !col.nullable {
                    return alter_error(515, format!(
                        "Cannot insert the value NULL into column '{}', table '{}.{}.{}'; column does not allow nulls. UPDATE fails.",
                        col.name, after.database, after.schema, after.name));
                }
                continue;
            }
            if col.clr_type.is_some() {
                row[index] = value;
                continue;
            }
            // O texto inteiro precisa caber, também quando o valor não era texto.
            let text = match ty {
                SqlType::VarChar { max: Some(_) } | SqlType::Char { .. } => Some(SqlType::VarChar { max: None }),
                SqlType::NVarChar { max: Some(_) } | SqlType::NChar { .. } => Some(SqlType::NVarChar { max: None }),
                _ => None,
            };
            let whole = text.map(|text| column_convert(col, &value, &text)).transpose()?;
            check_truncation(after, col, whole.as_ref().unwrap_or(&value), &ty)?;
            let converted = column_convert(col, &eval::check_native_type(&col.type_name, value.clone())?, &ty)?;
            rewrite |= converted != value;
            row[index] = converted;
        }
    }
    Ok(rewrite)
}

/// Cria o armazenamento de `meta` com as linhas e os índices do catálogo.
fn fill_table(cat: &mut CatalogManager, meta: &TableMeta, rows: &[Vec<SqlValue>]) -> CasResult<()> {
    let key = &meta.storage_key;
    let columns = meta.columns.iter()
        .map(|c| cassql_storage::ColumnDef { name: c.name.clone(), type_name: c.type_name.clone(), nullable: c.nullable })
        .collect();
    cat.storage().create_table(cassql_storage::TableDef { name: key.clone(), columns, pages: Vec::new() })?;
    for index in meta.indexes.iter().filter_map(|idx| meta.storage_index(idx)) {
        cat.storage().create_index(index)?;
    }
    for row in rows {
        let bytes = encode_storage_row(cat, key, row)?;
        let rid = cat.storage().insert_row_returning_id(key, bytes)?;
        cat.storage().maintain_indexes_on_insert(key, row, rid).map_err(|error| match error {
            // A chave nova ainda não está no catálogo: o nome da tabela entra aqui.
            CasError::Sql { number: 2601, message } => CasError::Sql {
                number: 1505,
                message: message.replace(&format!("{key}::"), "").replace(key, &format!("{}.{}", meta.schema, meta.name)),
            },
            error => error,
        })?;
    }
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
            session.remember_temp_table(&key);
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
        let Some(table) = cat.get_table_in_db(&db, &schema, raw_name) else {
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
        };
        if table.ledger.is_some() {
            let tid = session.current_txn.ok_or_else(|| CasError::Storage("DROP Ledger fora de uma transação.".into()))?;
            let table = table.clone();
            ledger::drop_table(engine, &mut cat, tid, table)?;
            continue;
        }
        if referencing_foreign_keys(&cat, (&db, &schema, raw_name)).any(|(source, ..)| source.object_id != table.object_id) {
            return alter_error(3726, format!("Could not drop object '{schema}.{raw_name}' because it is referenced by a FOREIGN KEY constraint."));
        }
        if let Some(tid) = session.current_txn {
            if let Some(tmeta) = cat.get_table_in_db(&db, &schema, raw_name).cloned() {
                let snap = cat.ddl_capture(&db, &schema, raw_name);
                let saved_rows: Vec<(u64, u16, Vec<u8>)> = cat
                    .storage_ref()
                    .scan_rows_with_ids(&tmeta.storage_key)?
                    .into_iter()
                    .map(|(r, b)| (r.page_id, r.slot_id, b))
                    .collect();
                let wal_payload = encode_wal_ddl_payload(tmeta.storage_key, snap, saved_rows);
                let mut wal = engine.wal.lock().unwrap();
                wal.append(tid.0, WalRecordType::DropTable { table: wal_payload })?;
                wal.flush()?;
            }
        }
        cat.drop_table_in_db(&db, &schema, raw_name).map_err(|error| {
            if cassql_core::det::is_raft_sql_v3() && !matches!(error, CasError::Sql { .. } | CasError::Invalid(_)) {
                deterministic_dml_error(error)
            } else { error }
        })?;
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
    drop_existing: bool,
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
        if drop_existing {
            return alter_error(40517, "DROP_EXISTING não é suportado em índices de tabelas temporárias.".into());
        }
        let key = tbl_name.to_ascii_lowercase();
        session.remember_temp_table(&key);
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
            if let Some(col) = tmeta.columns.iter().find(|col| col.name.eq_ignore_ascii_case(&cname)) {
                check_udt_key(tbl_name, col)?;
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
    let mut tbl_meta = cat
        .get_table_in_db(&db, &schema, tbl_name)
        .cloned()
        .ok_or_else(|| CasError::Sql {
            number: 1088,
            message: format!("Cannot find the object \"{}\".", table.full_name()),
        })?;

    if clustered != Some(true) && tbl_meta.disabled_clustered_index().is_some() {
        return alter_error(1987, format!("Cannot create nonclustered index '{name}' on table '{}' because its clustered index is disabled.", table.full_name()));
    }
    let existing = tbl_meta.indexes.iter().position(|index| index.name.eq_ignore_ascii_case(name));
    let replacing = match (drop_existing, existing) {
        (true, None) => return alter_error(7999, format!("Could not find any index named '{name}' for table '{}'.", table.full_name())),
        (false, Some(_)) => return alter_error(1913, format!("The operation failed because an index or statistics with name '{name}' already exists on table '{}.{}'.", tbl_meta.schema, tbl_meta.name)),
        (_, existing) => existing,
    };

    let col_names: Vec<String> = idx_cols.iter().map(|c| c.name.clone()).collect();
    if cassql_core::det::is_raft_sql_v3() {
        if tbl_meta.ledger.is_some() || tbl_meta.partition_map.is_some() || tbl_meta.internal || tbl_meta.queue.is_some() {
            return alter_error(40510, "Índice fora de tabela base Raft V3.".into());
        }
        if clustered == Some(true) {
            check_raft_clustered_count(1 + tbl_meta.indexes.iter().filter(|index| index.is_clustered).count())?;
        }
        check_raft_index_columns(&tbl_meta.columns, col_names.iter().map(String::as_str), include)?;
    }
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
    for &index in &col_idxs { check_udt_key(tbl_name, &tbl_meta.columns[index])?; }
    if cassql_core::det::is_raft_sql_v3() {
        cat.storage_ref().for_each_row(&tbl_meta.storage_key, |_, row| {
            let values = serde_json::from_slice::<Vec<SqlValue>>(row)?;
            check_raft_key_size(&col_idxs, &values)
        })?;
    }

    let filter = where_clause.map(|expr| IndexFilter::compile(&tbl_meta, expr)).transpose()?.unwrap_or_default();
    if unique {
        let constraint = replacing.is_some_and(|pos| {
            let index = &tbl_meta.indexes[pos];
            index.is_primary_key || index.is_unique_constraint
        });
        let collations = if constraint { Vec::new() } else { index_collations(&tbl_meta, &col_idxs) };
        let mut keys = HashSet::new();
        for record in cat.storage_ref().scan_rows(&tbl_meta.storage_key)? {
            ensure_not_interrupted(engine, session)?;
            let row = serde_json::from_slice::<Vec<SqlValue>>(&record)?;
            if filter.includes(&row) && !keys.insert(perf_key_bytes_collated(&row, &col_idxs, session.collation, &collations)) {
                return duplicate_key_error(&tbl_meta, name);
            }
        }
    }

    let mut cat_idx = IndexCatalogMeta {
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
    if let Some(pos) = replacing {
        let old = &tbl_meta.indexes[pos];
        if old.is_clustered && !cat_idx.is_clustered {
            return alter_error(1907, format!("Cannot recreate clustered index '{name}' as a nonclustered index."));
        }
        if cat_idx.is_clustered && !old.is_clustered && tbl_meta.indexes.iter().any(|index| index.is_clustered) {
            return alter_error(1902, format!("Cannot create more than one clustered index on table '{}.{}'.", tbl_meta.schema, tbl_meta.name));
        }
        let same_key = old.is_unique == cat_idx.is_unique && old.filter_expr == cat_idx.filter_expr
            && old.columns.len() == cat_idx.columns.len() && old.columns.iter().zip(&cat_idx.columns)
                .all(|(a, b)| a.name.eq_ignore_ascii_case(&b.name));
        let constraint = old.is_primary_key || old.is_unique_constraint;
        if constraint && (!same_key || old.is_clustered != cat_idx.is_clustered || old.columns.iter().zip(&cat_idx.columns)
            .any(|(a, b)| a.is_descending != b.is_descending)) {
            return alter_error(1907, format!("Cannot recreate index '{name}'. The new index definition does not match the constraint it enforces."));
        }
        if !same_key && cat.tables_in_db(&db).flat_map(|child| &child.constraints)
            .any(|c| foreign_key_index(&tbl_meta, c).is_some_and(|index| index.index_id == old.index_id)) {
            return alter_error(3723, format!("O índice '{name}' é usado por uma chave estrangeira."));
        }
        cat_idx.index_id = if cat_idx.is_clustered { 1 } else { old.index_id };
        cat_idx.name.clone_from(&old.name);
        cat_idx.is_primary_key = old.is_primary_key;
        cat_idx.is_unique_constraint = old.is_unique_constraint;
        tbl_meta.indexes[pos] = cat_idx;
        set_index_state(&mut tbl_meta, Some(name), false);
        with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture(&db, &schema, tbl_name)], |cat| {
            sync_indexes(cat, &tbl_meta)?;
            cat.replace_table(tbl_meta.clone())
        })?;
        drop(cat);
        engine.perf_keys.lock().unwrap().retain(|_, keys| keys.table != tbl_meta.storage_key);
        out.message = format!("Index '{name}' created.");
        return Ok(());
    }
    // Build and populate real B-Tree index over all existing rows in StorageManager!
    let storage_index = tbl_meta.storage_index(&cat_idx);
    let built = with_catalog_undo(engine, None, &mut cat, |cat| vec![cat.ddl_capture(&db, &schema, tbl_name)], |cat| {
        cat.create_index_in_db(&db, cat_idx)?;
        let Some(storage_index) = storage_index else { return Ok(()) };
        cat.storage().create_index(storage_index)?;
        let existing_rows = cat.storage_ref().scan_rows_with_ids(&tbl_meta.storage_key)?;
        for (rid, raw) in existing_rows {
            let vals: Vec<SqlValue> = serde_json::from_slice(&raw).map_err(|e| {
                CasError::Serde(format!("Linha ilegível ao criar o índice '{name}': {e}"))
            })?;
            ensure_not_interrupted(engine, session)?;
            cat.storage().maintain_indexes_on_insert(&tbl_meta.storage_key, &vals, rid)?;
        }
        ensure_not_interrupted(engine, session)
    });
    if let Err(e) = built {
        return if matches!(e, CasError::Sql { number: 2601, .. }) { duplicate_key_error(&tbl_meta, name) } else { Err(e) };
    }

    out.message = format!("Index '{}' created.", name);
    Ok(())
}

fn check_udt_key(table: &str, column: &ColumnMeta) -> CasResult<()> {
    if column.clr_type.as_ref().is_some_and(|ty| !ty.byte_ordered || ty.maximum == -1) {
        return Err(CasError::Sql { number: 1919, message: format!(
            "A coluna '{}' da tabela '{table}' tem um tipo inválido para chave de índice.", column.name) });
    }
    Ok(())
}

fn validate_udt_keys(table: &str, columns: &[ColumnMeta], constraints: &[ConstraintMeta]) -> CasResult<()> {
    for col in columns.iter().filter(|col| col.clr_type.is_some()) {
        let keyed = col.is_pk || constraints.iter().any(|constraint| match &constraint.kind {
            ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. }
            | ConstraintKind::ForeignKey { columns, .. } => columns.iter().any(|name| name.eq_ignore_ascii_case(&col.name)),
            _ => false,
        });
        if keyed { check_udt_key(table, col)?; }
    }
    Ok(())
}

fn validate_udt_fks(cat: &CatalogManager, (db, schema, table): (&str, &str, &str), cols: &[ColumnMeta], constraints: &[ConstraintMeta]) -> CasResult<()> {
    for constraint in constraints {
        let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } = &constraint.kind else { continue };
        if ref_schema.eq_ignore_ascii_case(schema) && ref_table.eq_ignore_ascii_case(table) {
            check_udt_fk(table, cols, columns, table, cols, ref_columns)?;
        } else if let Some(parent) = cat.get_table_in_db(db, ref_schema, ref_table) {
            check_udt_fk(table, cols, columns, &parent.name, &parent.columns, ref_columns)?;
        }
    }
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
        if (tbl_meta.ledger.is_some() || cassql_core::det::is_raft_sql_v3()) && tbl_meta.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name) && (i.is_primary_key || i.is_unique_constraint)) {
            return Err(CasError::Sql { number: 3723, message: format!("An explicit DROP INDEX is not allowed on index '{name}'. It is being used for constraint enforcement.") });
        }
        if cassql_core::det::is_raft_sql_v3() && referencing_foreign_keys(&cat, (&db, &schema, tbl_name))
            .any(|(_, constraint, _)| foreign_key_index(&tbl_meta, constraint).is_some_and(|index| index.name.eq_ignore_ascii_case(name))) {
            return alter_error(3723, format!("O índice '{name}' é usado por uma chave estrangeira."));
        }
        // O nome não diferencia maiúsculas, mas a chave do índice no armazenamento sim: o que sobrasse lá seguiria recusando
        // duplicatas. Alcança também a sobra de versões anteriores, que o catálogo já não lista.
        let full = format!("{}::{}", tbl_meta.storage_key, name).to_lowercase();
        let stored: Vec<_> = cat.storage_ref().list_table_indexes(&tbl_meta.storage_key).into_iter().filter(|i| i.name.to_lowercase() == full).collect();
        // Recusado por um arquivo preso, nada muda: o catálogo volta a listar o índice.
        if let Err(e) = cat.drop_index_in_db(&db, &schema, tbl_name, name) {
            if !matches!(e, CasError::Sql { number: 3701, .. }) {
                return Err(e);
            }
            if !if_exists && stored.is_empty() {
                return Err(e);
            }
        }
        for index in stored {
            if let Err(e) = cat.storage().drop_index_or_keep(&index.name) {
                let _ = cat.replace_table(tbl_meta);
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

/// The lexer counts characters; a slice needs bytes.
fn byte_offset(sql: &str, chars: usize) -> usize {
    sql.char_indices().nth(chars).map_or(sql.len(), |(i, _)| i)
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
                return sql[byte_offset(sql, st.span.offset + st.span.len)..].trim().to_string();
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
        if !cat.object_name_taken(&db, &schema, name.name()) {
            for trigger in cat.list_triggers_for_table(&db, &schema, name.name()) {
                drop_permissions(engine, session.current_txn, &db, PermClass::Object, &format!("{}.{}", trigger.schema, trigger.name))?;
            }
        }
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
    external: Option<&cassql_sql_parser::ExternalName>,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let body_sql = extract_body_after_as(raw_sql);
    let full_def = raw_sql.unwrap_or(&body_sql).trim().to_string();
    sec::check_module_user(engine, session, &db, &full_def)?;
    if external.is_some() { clr::validate_defaults(params)?; }
    let params = convert_proc_params(params);
    let external = external.map(|ext| {
        if name.name().starts_with('#') { return Err(CasError::Sql { number: 40517, message: "Procedures CLR temporárias não são suportadas.".into() }); }
        clr::bind_procedure(engine, session, &db, ext, &params)
    }).transpose()?;
    let pmeta = ProcedureMeta {
        external,
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: name.name().to_string(),
        params,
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
    if pmeta.external.is_some() {
        let change = |cat: &mut CatalogManager| if is_alter || (or_alter && exists) {
            cat.alter_procedure_in_db(&db, pmeta).map(|_| ())
        } else { cat.create_procedure_in_db(&db, pmeta).map(|_| ()) };
        with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture_beside_table(&db, &schema, name.name())], change)?;
        out.message = format!("Procedure CLR '{}' registrada.", name.full_name());
        return Ok(());
    }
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
    session: &mut SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    params: &[ProcParam],
    returns: &FunctionReturn,
    external: Option<&cassql_sql_parser::ExternalName>,
    null_on_null_input: bool,
    body: &[Statement],
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let body_sql = extract_body_after_as(raw_sql);
    let full_def = raw_sql.unwrap_or(&body_sql).trim().to_string();
    let (kind, return_type, return_columns) = match returns {
        FunctionReturn::Scalar(dt) => (FunctionKind::Scalar, data_type_to_string(dt), Vec::new()),
        FunctionReturn::Table => (FunctionKind::InlineTable, "TABLE".into(), Vec::new()),
        FunctionReturn::TableVar { .. } => (FunctionKind::MultiStatementTable, "TABLE".into(), Vec::new()),
        FunctionReturn::ClrTable { columns } => (FunctionKind::InlineTable, "TABLE".into(), columns.iter().map(|(name, ty)| ColumnMeta {
            name: name.clone(), type_name: data_type_to_string(ty), nullable: true, ..ColumnMeta::default()
        }).collect()),
    };
    sec::check_module_user(engine, session, &db, &full_def)?;
    if external.is_some() { clr::validate_defaults(params)?; }
    let params = convert_proc_params(params);
    if external.is_none() && kind == FunctionKind::Scalar {
        clr::check_function_returns(engine, session, &db, &params, &return_type, body)?;
    }
    let external = external.map(|external| {
        if matches!(returns, FunctionReturn::ClrTable { .. }) {
            clr::bind_table(engine, session, &db, external, &params, &return_columns)
        } else {
            clr::bind_scalar(engine, session, &db, external, &params, &return_type)
        }
    }).transpose()?;
    let fmeta = FunctionMeta {
        null_on_null_input: external.as_ref().and(null_on_null_input.then_some(true)),
        external,
        return_columns,
        object_id: 0,
        database: db.clone(),
        schema: schema.clone(),
        name: name.name().to_string(),
        kind,
        params,
        return_type,
        body_sql,
        definition_sql: full_def,
        created_at_ms: 0,
        modified_at_ms: 0,
    };
    let mut cat = engine.catalog.lock().unwrap();
    let exists = cat.get_function_in_db(&db, &schema, name.name()).is_some();
    if exists && (is_alter || or_alter) {
        ledger::check_function_in_use(&cat, &db, &schema, name.name(), 3729)?;
    }
    if fmeta.external.is_some() {
        let change = |cat: &mut CatalogManager| if is_alter || (or_alter && exists) {
            cat.alter_function_in_db(&db, fmeta).map(|_| ())
        } else { cat.create_function_in_db(&db, fmeta).map(|_| ()) };
        with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture_beside_table(&db, &schema, name.name())], change)?;
        out.message = format!("Função CLR '{}' registrada.", name.full_name());
        return Ok(());
    }
    if is_alter || (or_alter && exists) {
        cat.alter_function_in_db(&db, fmeta)?;
        out.message = format!("Function '{}' altered.", name.full_name());
    } else {
        cat.create_function_in_db(&db, fmeta)?;
        out.message = format!("Function '{}' created.", name.full_name());
    }
    Ok(())
}

/// Comando com efeito colateral no corpo é recusado já no `CREATE`/`ALTER FUNCTION`; a função gravada antes disso continua rodando.
/// Como no SQL Server, `EXEC` de procedure e gravação em objeto que ainda não existe passam aqui.
/// ponytail: lá quem recusa esses dois é a execução (557 e 443), que aqui ainda não confere.
fn check_function_effects(engine: &Engine, session: &mut SessionState, db: &str, body: &[Statement]) -> CasResult<()> {
    use cassql_sql_parser::{AlterRoleAction, ClrStmt, ExecTarget};
    let syntax = |word: &str| Err(CasError::Sql { number: 156, message: format!("Incorrect syntax near the keyword '{word}'.") });
    let line = session.cur_line;
    for statement in body {
        let operator = match statement {
            Statement::Label(label) => {
                if let Some(line) = label.strip_prefix(cassql_sql_parser::LINE_MARKER_PREFIX).and_then(|line| line.parse().ok()) {
                    session.cur_line = line;
                }
                continue;
            }
            Statement::Block(body) => { check_function_effects(engine, session, db, body)?; continue; }
            Statement::TryCatch { try_body, catch_body } => {
                check_function_effects(engine, session, db, try_body)?;
                check_function_effects(engine, session, db, catch_body)?;
                continue;
            }
            Statement::If { then_branch, else_branch, .. } => {
                check_function_effects(engine, session, db, std::slice::from_ref(then_branch))?;
                if let Some(branch) = else_branch { check_function_effects(engine, session, db, std::slice::from_ref(branch))?; }
                continue;
            }
            Statement::While { body, .. } => { check_function_effects(engine, session, db, std::slice::from_ref(body))?; continue; }
            Statement::Insert { source: InsertSource::Exec(_), .. } => "INSERT EXEC".into(),
            Statement::Insert { ctes, table, output, .. } if function_dml_writes(engine, db, ctes, table, &[], output) => "INSERT".into(),
            Statement::Merge { ctes, target, output, .. } if function_dml_writes(engine, db, ctes, target, &[], output) => "MERGE".into(),
            Statement::Update { ctes, target, from, output, where_clause, .. } | Statement::Delete { ctes, target, from, output, where_clause, .. }
                if function_dml_writes(engine, db, ctes, target, from, output) => {
                let verb = if matches!(statement, Statement::Update { .. }) { "UPDATE" } else { "DELETE" };
                let cursor = matches!(where_clause, Some(Expr::Function { name, .. }) if name.name() == "CURRENT_OF");
                format!("{verb}{}", if cursor { " CURSOR" } else { "" })
            }
            Statement::Query(q) if query::leftmost_select_into(&q.body).is_some() => "SELECT INTO".into(),
            Statement::Exec(call) if matches!(call.target, ExecTarget::DynamicSql(_)) => "EXECUTE STRING".into(),
            Statement::TruncateTable { .. } => "TRUNCATE TABLE".into(),
            Statement::CreateTable { .. } => "CREATE TABLE".into(),
            Statement::AlterTable { .. } => "ALTER TABLE".into(),
            Statement::CreateIndex { .. } => "CREATE INDEX".into(),
            Statement::DropIndex { .. } => "DROP INDEX".into(),
            // `STATISTICS` não faz nada no casSQL.
            Statement::AlterIndex { action, .. } if action != "STATISTICS" => "ALTER INDEX".into(),
            Statement::DropTable { .. } | Statement::DropView { .. } | Statement::DropProcedure { .. } | Statement::DropFunction { .. }
            | Statement::DropTrigger { .. } | Statement::DropSequence { .. } | Statement::DropSynonym { .. }
            | Statement::Clr(ClrStmt::DropAggregate { .. }) => "DROP OBJECT".into(),
            Statement::CreateType { .. } | Statement::Clr(ClrStmt::CreateExternalType { .. }) => "CREATE TYPE".into(),
            Statement::DropType { .. } => "DROP TYPE".into(),
            Statement::CreateSequence { .. } | Statement::AlterSequence { .. } => "CREATE SEQUENCE".into(),
            Statement::CreateSynonym { .. } => "CREATE SYNONYM".into(),
            Statement::AlterSchema { .. } => "ALTER SCHEMA".into(),
            Statement::DropSchema { .. } => "DROP SCHEMA".into(),
            Statement::CreateDatabase { .. } | Statement::AttachDatabase { .. } => "CREATE DATABASE".into(),
            Statement::AlterDatabase { .. } => "ALTER DATABASE".into(),
            Statement::DropDatabase { .. } => "DROP DATABASE".into(),
            Statement::AlterServerAffinity { .. } => "ALTER SERVER CONFIGURATION".into(),
            Statement::EnableDisableTrigger { .. } => "ENABLE DISABLE TRIGGER".into(),
            Statement::CreateLogin { .. } => "CREATE LOGIN".into(),
            Statement::AlterLogin { .. } => "ALTER LOGIN".into(),
            Statement::DropLogin { .. } => "DROP LOGIN".into(),
            Statement::CreateUser { .. } => "CREATE USER".into(),
            Statement::AlterUser { .. } => "ALTER USER".into(),
            Statement::DropUser { .. } => "DROP USER".into(),
            Statement::CreateRole { .. } => "CREATE ROLE".into(),
            Statement::AlterRole { action: AlterRoleAction::NewName(_), .. } => "ALTER ROLE".into(),
            Statement::AlterRole { .. } => "ADD/DROP ROLE MEMBER".into(),
            Statement::DropRole { .. } => "DROP ROLE".into(),
            Statement::CreateServerRole { .. } => "CREATE SERVER ROLE".into(),
            Statement::AlterServerRole { action: AlterRoleAction::NewName(_), .. } => "ALTER SERVER ROLE".into(),
            Statement::AlterServerRole { .. } => "ADD/DROP SERVER ROLE MEMBER".into(),
            Statement::DropServerRole { .. } => "DROP SERVER ROLE".into(),
            Statement::Permission { .. } => "GRANT".into(),
            Statement::AlterAuthorization { .. } => "ALTER AUTHORIZATION".into(),
            Statement::CryptoDdl { verb, kind, .. } => format!("{verb} {kind}"),
            Statement::Clr(ClrStmt::CreateAssembly { .. }) => "CREATE ASSEMBLY".into(),
            Statement::Clr(ClrStmt::AlterAssembly { .. }) => "ALTER ASSEMBLY".into(),
            Statement::Clr(ClrStmt::DropAssembly { .. }) => "DROP ASSEMBLY".into(),
            Statement::Clr(ClrStmt::CreateAggregate { .. }) => {
                return Err(CasError::Sql { number: 178, message: "A RETURN statement with a return value cannot be used in this context.".into() });
            }
            Statement::Backup { kind: BackupKind::Database, .. } => "BACKUP DATABASE".into(),
            Statement::Backup { kind: BackupKind::Log, .. } => "BACKUP LOG".into(),
            Statement::Restore { kind: RestoreKind::Database, .. } => "RESTORE DATABASE".into(),
            Statement::Restore { kind: RestoreKind::Log, .. } => "RESTORE LOG".into(),
            Statement::Restore { .. } => "RESTORE HEADERONLY".into(),
            Statement::Reconfigure { .. } => "CONFIGURE".into(),
            Statement::Dbcc { .. } => "DBCC".into(),
            Statement::BeginTran { .. } => "BEGIN TRANSACTION".into(),
            Statement::Commit { .. } => "COMMIT TRANSACTION".into(),
            Statement::Rollback { .. } => "ROLLBACK TRANSACTION".into(),
            Statement::SaveTran { .. } => "SAVEPOINT".into(),
            Statement::CreateView { or_alter: true, .. } | Statement::CreateProcedure { or_alter: true, .. }
            | Statement::CreateFunction { or_alter: true, .. } | Statement::CreateTrigger { or_alter: true, .. } => return syntax("OR"),
            Statement::CreateView { .. } | Statement::AlterView { .. } => return syntax("VIEW"),
            Statement::CreateProcedure { .. } | Statement::AlterProcedure { .. } => return syntax("PROCEDURE"),
            Statement::CreateFunction { .. } | Statement::AlterFunction { .. } => return syntax("FUNCTION"),
            Statement::CreateTrigger { .. } | Statement::AlterTrigger { .. } => return syntax("TRIGGER"),
            Statement::CreateSchema { .. } => return syntax("SCHEMA"),
            _ => continue,
        };
        return Err(CasError::Sql { number: 443, message: format!("Invalid use of a side-effecting operator '{operator}' within a function.") });
    }
    session.cur_line = line; // o que falhar depois é do `CREATE`
    Ok(())
}

/// Estado do 443 conforme o operador citado na mensagem.
fn function_effect_state(message: &str) -> u8 {
    let Some(operator) = message.strip_prefix("Invalid use of a side-effecting operator '").and_then(|rest| rest.split('\'').next()) else { return 1 };
    match operator {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "TRUNCATE TABLE" | "SELECT INTO" | "CREATE TABLE" | "ALTER TABLE" | "CREATE TYPE" | "DROP TYPE"
        | "CREATE DATABASE" | "ALTER DATABASE" | "DROP DATABASE" | "BACKUP DATABASE" | "BACKUP LOG" | "RESTORE DATABASE" | "RESTORE LOG"
        | "RESTORE HEADERONLY" | "CONFIGURE" | "DBCC" | "BEGIN TRANSACTION" | "COMMIT TRANSACTION" | "ROLLBACK TRANSACTION" | "SAVEPOINT" => 15,
        _ => 14,
    }
}

/// O comando grava fora das variáveis de tabela, ou devolve linhas pelo `OUTPUT` sem `INTO`?
fn function_dml_writes(engine: &Engine, db: &str, ctes: &[Cte], target: &ObjectName, from: &[TableWithJoins], output: &Option<OutputClause>) -> bool {
    let cat = engine.catalog.lock().unwrap();
    output.as_ref().is_some_and(|output| output.into_table.as_ref().is_none_or(|into| function_target_exists(&cat, db, &[], into, &[])))
        || function_target_exists(&cat, db, ctes, target, from)
}

/// O alvo chega a uma tabela ou view do catálogo? O nome de uma parte é primeiro o de um item do FROM, depois o de uma CTE.
fn function_target_exists(cat: &CatalogManager, db: &str, ctes: &[Cte], target: &ObjectName, from: &[TableWithJoins]) -> bool {
    if target.parts.len() == 1 {
        let mut items = Vec::new();
        from_items(from, &mut items);
        if let Some(item) = items.into_iter().find(|item| exposed_name(item).is_some_and(|(name, _)| name.eq_ignore_ascii_case(target.name()))) {
            return function_item_exists(cat, db, ctes, item);
        }
        if let Some(i) = ctes.iter().rposition(|cte| cte.name.eq_ignore_ascii_case(target.name())) { return function_query_exists(cat, db, &ctes[..i], &ctes[i].query); }
        if target.name().starts_with('@') { return false; }
    }
    let (db, schema, name) = resolve_object_with_synonym(cat, db, target);
    cat.get_object_id(&db, &schema, &name).is_some()
}

fn function_item_exists(cat: &CatalogManager, db: &str, ctes: &[Cte], item: &TableFactor) -> bool {
    match item {
        TableFactor::Table { name, .. } | TableFactor::TableFunction { name, .. } => function_target_exists(cat, db, ctes, name, &[]),
        TableFactor::Derived { subquery, .. } => function_query_exists(cat, db, ctes, subquery),
        TableFactor::NestedJoin(_) => false, // `from_items` já o abriu
    }
}

/// Com mais de uma origem, basta uma ser variável de tabela para passar: ao rodar, o comando dá 4405.
fn function_query_exists(cat: &CatalogManager, db: &str, ctes: &[Cte], q: &cassql_sql_parser::Query) -> bool {
    let SetExpr::Select(select) = &q.body else { return false };
    let ctes: Vec<Cte> = ctes.iter().chain(&q.ctes).cloned().collect();
    let mut items = Vec::new();
    from_items(&select.from, &mut items);
    !items.is_empty() && items.into_iter().all(|item| function_item_exists(cat, db, &ctes, item))
}

/// 134 e 10700 já no `CREATE`/`ALTER FUNCTION`; a função gravada antes disso é recusada só na chamada.
fn check_table_params(engine: &Engine, session: &SessionState, params: &[ProcParam], returns: &FunctionReturn,
    body: &[Statement]) -> CasResult<()> {
    let names: Vec<&str> = params.iter().filter(|p| p.readonly).map(|p| p.name.as_str()).collect();
    if names.is_empty() { return Ok(()); }
    let declared = |name: &str| if names.iter().any(|p| p.eq_ignore_ascii_case(name)) {
        Err(CasError::Sql { number: 134, message: format!("A variável '{}' já foi declarada.", name) })
    } else { Ok(()) };
    if let FunctionReturn::TableVar { name, .. } = returns { declared(name)?; }
    let mut pending: Vec<&Statement> = body.iter().collect();
    while let Some(statement) = pending.pop() {
        let (target, output) = match statement {
            Statement::Block(body) => { pending.extend(body); continue; }
            Statement::TryCatch { try_body, catch_body } => { pending.extend(try_body.iter().chain(catch_body)); continue; }
            Statement::If { then_branch, else_branch, .. } => {
                pending.push(then_branch);
                pending.extend(else_branch.as_deref());
                continue;
            }
            Statement::While { body, .. } => { pending.push(body); continue; }
            Statement::Declare { items } => {
                for item in items {
                    let (cassql_sql_parser::DeclareItem::Var { name, .. } | cassql_sql_parser::DeclareItem::TableVar { name, .. }) = item;
                    declared(name)?;
                }
                continue;
            }
            Statement::Insert { table, output, .. } | Statement::Merge { target: table, output, .. } => (table.clone(), output),
            Statement::Update { ctes, target, from, output, .. } | Statement::Delete { ctes, target, from, output, .. } => {
                (dml_target(engine, session, ctes, target, from)?.0, output)
            }
            _ => continue,
        };
        for name in std::iter::once(&target).chain(output.as_ref().and_then(|out| out.into_table.as_ref())) {
            if name.parts.len() == 1 && names.iter().any(|p| p.eq_ignore_ascii_case(name.name())) {
                return Err(CasError::Sql { number: 10700, message: format!("O parâmetro de tabela '{}' é READONLY.", name.name()) });
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_create_or_alter_trigger(
    engine: &Engine,
    session: &mut SessionState,
    or_alter: bool,
    is_alter: bool,
    name: &ObjectName,
    table: &ObjectName,
    timing: AstTriggerTiming,
    events: &[AstTriggerEvent],
    external: Option<&cassql_sql_parser::ExternalName>,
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
    sec::check_module_user(engine, session, &db, &full_def)?;
    let external = external.map(|external| clr::bind_trigger(engine, session, &db, external)).transpose()?;
    let tmeta = TriggerMeta {
        external,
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
    // Como no SQL Server, a tabela é conferida antes do gatilho.
    if !cat.table_exists_in_db(&db, &tmeta.table_schema, &tmeta.table_name)
        && cat.get_view_in_db(&db, &tmeta.table_schema, &tmeta.table_name).is_none()
    {
        return Err(CasError::Sql {
            number: 8197,
            message: format!("The object '{}.{}' does not exist or is invalid for this operation.", tmeta.table_schema, tmeta.table_name),
        });
    }
    let parent = cat.get_trigger_in_db(&db, &schema, name.name()).map(|t| (t.table_schema.clone(), t.table_name.clone()));
    let exists = parent.is_some();
    if is_alter && !exists {
        let message = format!("Invalid object name '{}'.", name.full_name());
        session.raised = Some(CatchErrorInfo { number: 208, message: message.clone(), severity: 16, state: 6, procedure: None, line: 1 });
        return Err(CasError::Sql { number: 208, message });
    }
    if (is_alter || or_alter) && parent.is_some_and(|(s, t)| {
        !(s.eq_ignore_ascii_case(&tmeta.table_schema) && t.eq_ignore_ascii_case(&tmeta.table_name))
    }) {
        return Err(CasError::Sql {
            number: 2110,
            message: format!(
                "Cannot alter trigger '{}' on '{}' because this trigger does not belong to this object. Specify the correct trigger name or the correct target object name.",
                name.full_name(), table.full_name()
            ),
        });
    }
    if tmeta.external.is_some() {
        let change = |cat: &mut CatalogManager| {
            if is_alter || (or_alter && exists) {
                cat.alter_trigger_in_db(&db, tmeta).map(|_| ())
            } else {
                cat.create_trigger_in_db(&db, tmeta).map(|_| ())
            }
        };
        with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture_beside_table(&db, &schema, name.name())], change)?;
        out.message = format!("Gatilho CLR '{}' registrado.", name.full_name());
        return Ok(());
    }
    if is_alter || (or_alter && exists) {
        cat.alter_trigger_in_db(&db, tmeta)?;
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
        // Só o confirmado vai para o backup, e o catálogo não tem como separar um DDL ainda aberto.
        let open = engine.txn.lock().unwrap().other_active_undo(None);
        if has_open_ddl(engine, &canon) {

            return Err(CasError::Sql {
                number: 3023,
                message: format!("Backup, file manipulation operations (such as ALTER DATABASE ADD FILE) and encryption changes on a database must be serialized. \
                    An open transaction has uncommitted schema changes in database '{canon}'. Reissue the statement after it ends."),
            });
        }
        let changed: HashSet<&String> = open.iter().filter_map(|e| match e {
            UndoEntry::Insert { table, .. } | UndoEntry::Update { table, .. } | UndoEntry::Delete { table, .. } => Some(table),
            _ => None,
        }).collect();
        for key in cat.all_tables_in_db(&canon).map(|t| &t.storage_key).filter(|key| changed.contains(key)) {
            let rows = cat.storage_ref().scan_rows_with_ids(key)?;
            opts.committed_rows.insert(key.clone(), confirmed_rows(rows, &open, key));
        }
        cat.flush_identity_exact()?;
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
        if let Some(id) = cat.get_database(&canon).map(|db| db.database_id) { forget_ms_base(engine, id)?; }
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
    // A master key nasce fechada nesta hierarquia. Se não abrir, o erro sai na leitura do certificado.
    let _ = kh.open_database_master_key_by_smk("master");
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

fn restore_broker_option(options: &[RestoreOption]) -> CasResult<Option<cassql_catalog::BrokerDatabaseOption>> {
    let mut mode = None;
    for option in options {
        let RestoreOption::Custom(name, _) = option else { continue };
        let Some(value) = cassql_catalog::BrokerDatabaseOption::parse(name) else { continue };
        broker::reject_cluster()?;
        if value == cassql_catalog::BrokerDatabaseOption::Disable || mode.replace(value).is_some() {
            return Err(CasError::Sql { number: 102, message: format!("Opção do Service Broker inválida no RESTORE: '{name}'.") });
        }
    }
    Ok(mode)
}

fn restore_allows_errors(options: &[RestoreOption]) -> bool {
    options.iter().any(|o| matches!(o, RestoreOption::Custom(k, _) if k.eq_ignore_ascii_case("CONTINUE_AFTER_ERROR")))
}

/// Banco em RESTORING à espera do diferencial de um backup da Microsoft: o id dele e o backup completo.
pub(crate) fn ms_pending(engine: &Engine, name: &str) -> CasResult<Option<(i32, cassql_backup::msbak::PendingBase)>> {
    let id = engine.catalog.lock().unwrap().get_database(name).filter(|db| db.state == DatabaseState::Restoring).map(|db| db.database_id);
    let Some(id) = id else { return Ok(None) };
    Ok(cassql_backup::msbak::PendingBase::load(&engine.data_dir, id)?.map(|base| (id, base)))
}

/// O RESTORE nativo mantém o id do banco: uma referência que sobrasse valeria para os dados novos.
fn forget_ms_base(engine: &Engine, id: i32) -> CasResult<()> {
    use cassql_backup::msbak::PendingBase;
    PendingBase::forget(&engine.data_dir, id);
    if matches!(PendingBase::load(&engine.data_dir, id), Ok(None)) { return Ok(()); }
    Err(CasError::Storage(format!("Não foi possível apagar ms_restore_{id}.json, de um RESTORE anterior. Apague o arquivo antes de continuar.")))
}

/// RESTORE de backup da Microsoft: o completo, ou o completo WITH NORECOVERY e depois o diferencial WITH RECOVERY.
fn exec_restore_ms(
    engine: &Engine, session: &SessionState, ms: cassql_backup::msbak::MsBackup, sources: &[PathBuf],
    mut opts: RestoreOptions, allow_fuzzy: bool, out: &mut ExecResult,
) -> CasResult<()> {
    use cassql_backup::msbak::PendingBase;
    let set = ms.set(opts.file_number)?;
    let no = |why: &str| Err(CasError::NotImplemented(format!("cannot restore the Microsoft SQL Server backup: {why}")));
    if opts.is_log_restore || set.kind == 'L' {
        return no("RESTORE LOG and transaction log backups are not supported; only a full backup, or a full one WITH NORECOVERY followed by its differential");
    }
    if matches!(opts.recovery_mode, RecoveryMode::Standby(_)) {
        return no("WITH STANDBY is not supported");
    }
    if opts.stop_at.is_some() || opts.stop_mark.is_some() {
        return no("STOPAT, STOPATMARK and STOPBEFOREMARK are not supported");
    }
    let wait = opts.recovery_mode == RecoveryMode::NoRecovery;
    let name = opts.target_db_name.clone().unwrap_or_else(|| set.db_name.clone());
    let pending = ms_pending(engine, &name)?;
    let ms = match set.kind {
        'I' if wait => return no("a differential backup WITH NORECOVERY would wait for a log backup, which is not supported; use WITH RECOVERY"),
        'I' => {
            let Some((_, base)) = &pending else {
                return Err(if engine.catalog.lock().unwrap().database_exists(&name) {
                    CasError::Sql { number: 3117, message: "The log or differential backup cannot be restored because no files are ready to rollforward.".into() }
                } else {
                    CasError::Sql { number: 3118, message: format!("The database \"{name}\" does not exist. RESTORE can only create a database when restoring either a full backup or a file backup of the primary file.") }
                });
            };
            opts.replace = true;
            ms.over_base(opts.file_number, &base.open(&engine.data_dir)?, base.file_number, &engine.data_dir)?
        }
        'D' if wait => {
            let (name, existing) = attach::restore_ms_target(engine, &ms, &opts)?;
            ms.verify(opts.file_number, opts.require_checksum)?;
            let base = PendingBase::new(sources, &ms, opts.file_number)?;
            let mut cat = engine.catalog.lock().unwrap();
            let mut mark = None;
            let id = match &existing {
                Some(db) => {
                    if database_feature_ddl_in_progress(engine, &name) || has_open_ddl(engine, &name)
                        || ledger::has_open_changes(&cat, &engine.txn.lock().unwrap(), &name) {
                        return Err(CasError::Sql { number: 3101, message: format!("Exclusive access could not be obtained because the database '{name}' is in use.") });
                    }
                    settle_aborts(engine, &mut cat)?;
                    db.database_id
                }
                None => {
                    sec::check_new_name(engine, &cat, &name)?;
                    let id = cat.create_database(&name)?.database_id;
                    mark = Some(attach::open_mark(engine, id).inspect_err(|_| { let _ = cat.drop_database(&name); })?);
                    id
                }
            };
            // O banco existente guarda os dados dele, sem acesso, até o novo ficar completo. A referência é gravada antes do estado:
            // um banco em RESTORING sem ela não sai mais daí, e a abertura apaga a que sobrar de um banco aberto.
            let held = if existing.is_none() { claim_database_name(engine, session, &name) } else { Ok(()) }
                .and_then(|()| base.save(&engine.data_dir, id))
                .and_then(|()| cat.alter_database_state(&name, DatabaseState::Restoring))
                .and_then(|()| mark.as_deref().map_or(Ok(()), attach::close_mark));
            if held.is_err() {
                match &pending {
                    Some((_, old)) => { let _ = old.save(&engine.data_dir, id); }
                    None => PendingBase::forget(&engine.data_dir, id),
                }
                if let Some(db) = &existing {
                    let _ = cat.alter_database_state(&name, db.state);
                } else {
                    if cat.drop_database(&name).is_ok() {
                        if let Some(mark) = &mark { let _ = std::fs::remove_file(mark); }
                    }
                    let _ = engine.auth.drop_database_security(&name);
                }
            }
            held?;
            out.push_info(format!(
                "RESTORE DATABASE successfully processed database '{name}' from a Microsoft SQL Server backup ('{}', FILE = {}) WITH NORECOVERY: it stays in RESTORING. \
                 The data is imported with the differential backup or RESTORE DATABASE ... WITH RECOVERY; until then keep the backup file(s) as they are.",
                ms.set(opts.file_number)?.db_name, opts.file_number,
            ));
            return Ok(());
        }
        _ if wait => return no("WITH NORECOVERY is only supported for a full database backup"),
        _ => ms,
    };
    attach::exec_restore_ms(engine, session, &ms, &opts, pending.as_ref().map(|(_, base)| base), allow_fuzzy, out)?;
    if let Some((id, _)) = pending { PendingBase::forget(&engine.data_dir, id); }
    Ok(())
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
        cat.flush_identity_exact()?;
        cat.storage().checkpoint()?;
        let mut wal = engine.wal.lock().unwrap();
        wal.resolve_aborts()?;
        wal.append(0, WalRecordType::Checkpoint)?;
        wal.flush()?;
        Ok(cat.storage_ref().buffer_pool_stats().capacity)
    };
    let install = |cat: &mut CatalogManager, mut restored: CatalogManager| -> CasResult<()> {
        clr::clear(engine);
        set_wal_hook(restored.storage(), &engine.wal);
        restored.storage().set_page_reuse(true);
        // Com tabela ilegível o marcador de índices continua, e o Drop regravaria o catálogo antigo por cima do restaurado.
        cat.storage().require_recovery();
        *cat = restored;
        ledger::reload(engine, cat)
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
        let _broker_pause = broker::pause_activation(engine, session, &canon)?;
        let broker_option = restore_broker_option(options)?;
        if let Some((_, base)) = ms_pending(engine, &canon)? {
            let recovery_mode = options.iter().find_map(|o| match o { RestoreOption::Standby(p) => Some(RecoveryMode::Standby(p.into())), _ => None })
                .unwrap_or(RecoveryMode::Recovery);
            let opts = RestoreOptions { target_db_name: Some(canon), file_number: base.file_number, is_log_restore: kind == RestoreKind::Log, replace: true,
                recovery_mode, broker: broker_option, user_name: session.login_name.clone(), ..Default::default() };
            return exec_restore_ms(engine, session, base.open(&engine.data_dir)?, &[], opts, restore_allows_errors(options), out);
        }
        {
            let mut cat_guard = engine.catalog.lock().unwrap();
            let capacity = prepare(&mut cat_guard)?;
            let restored = if let Some(option) = broker_option {
                let result = cassql_backup::engine::complete_recovery_with_broker(&engine.data_dir, &canon, option, capacity);
                if let Err(CasError::Sql { number: 3414, message }) = &result {
                    cat_guard.storage().require_recovery();
                    engine.wal.lock().unwrap().require_recovery(message.clone());
                }
                result?.1
            } else {
                cassql_backup::complete_recovery_db(&engine.data_dir, &canon)?;
                CatalogManager::open_for_restore(engine.data_dir.clone(), capacity)?
            };
            install(&mut cat_guard, restored)?;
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
    let sources: Vec<PathBuf> = std::iter::once(&path_buf).chain(&extra_sources).cloned().collect();
    if sources.len() > 1 && matches!(kind, RestoreKind::HeaderOnly | RestoreKind::FileListOnly | RestoreKind::LabelOnly) {
        cassql_backup::msbak::MsBackup::check_device_count(path, sources.len())?;
    }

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
                b[..4].copy_from_slice(&lbl.media_family_id.to_be_bytes());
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
                SqlValue::Bool(lbl.is_compressed),
            ]];
            out.push_result_set(ResultSet { columns, rows });
            Ok(())
        }
        RestoreKind::VerifyOnly => {
            let vr = if let Some(ms) = cassql_backup::msbak::MsBackup::open_set(&sources, file_num, &engine.data_dir)? {
                ms.verify(file_num, with_checksum)?
            } else {
                cassql_backup::restore_verifyonly_opts(path, file_num, with_checksum)?
            };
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
                broker: restore_broker_option(options)?,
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
            let ms = cassql_backup::msbak::MsBackup::open_set(&sources, opts.file_number, &engine.data_dir)?;
            let inferred_database = if database.is_none() {
                match &ms {
                    Some(ms) => Some(ms.set(opts.file_number)?.db_name.clone()),
                    None => restore_headeronly(path)?.into_iter().find(|header| header.position == opts.file_number)
                        .map(|header| header.database_name),
                }
            } else { None };
            let restore_target = database.or(inferred_database.as_deref());
            let _broker_pause = restore_target.map(|db| broker::pause_activation(engine, session, db)).transpose()?;
            if let Some(n) = restore_target {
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
            if let Some(ms) = ms {
                return exec_restore_ms(engine, session, ms, &sources, opts, restore_allows_errors(options), out);
            }

            // Só um backup completo substitui a espera por um diferencial da Microsoft; log e diferencial do casSQL são de outra base.
            if restore_target.map(|db| ms_pending(engine, db)).transpose()?.flatten().is_some() && (kind == RestoreKind::Log
                || restore_headeronly(path)?.iter().any(|header| header.position == opts.file_number && header.backup_kind == "I")) {
                return Err(CasError::Sql { number: 3136, message: format!("The backup in '{}' does not follow the Microsoft SQL Server full backup that this database is waiting on. \
                    Restore the differential of that full backup, or finish with RESTORE DATABASE ... WITH RECOVERY.", path.display()) });
            }
            for device in std::iter::once(path).chain(opts.extra_sources.iter().map(|p| p.as_path())) {
                if cassql_backup::engine::backup_is_incomplete(device)? {
                    out.push_info(format!("Warning: the backup file '{}' is incomplete, its closing blocks are missing. The selected backup set was read, \
                        but a later one may have been lost.", device.display()));
                }
            }
            if let Some(cert) = cassql_backup::engine::backup_encryptor(path, opts.file_number)? {
                opts.decryption_key = Some(cassql_exec_backup_cert_key(engine, &cert)?);
            }

            // Hold catalog lock during restore & reload live CatalogManager immediately after!
            let (report, hist) = {
                let mut cat_guard = engine.catalog.lock().unwrap();
                let before: Vec<String> = cat_guard.list_databases().into_iter().map(|d| d.name.to_lowercase()).collect();
                let previous_id = database.and_then(|name| cat_guard.get_database(name)).map(|db| db.database_id);
                if let Some(name) = database { sec::check_new_name(engine, &cat_guard, name)?; }
                let capacity = prepare(&mut cat_guard)?;
                let owners = permission_owners(engine, &cat_guard, database.unwrap_or_default());
                let restored = cassql_backup::engine::restore_database_live(
                    path, &engine.data_dir, &opts, capacity,
                );
                if let Err(CasError::Sql { number: 3414, message }) = &restored {
                    cat_guard.storage().require_recovery();
                    engine.wal.lock().unwrap().require_recovery(message.clone());
                }
                let (rep, model_catalog) = restored?;
                install(&mut cat_guard, model_catalog)?;
                if kind == RestoreKind::Database {
                    if let Some(id) = previous_id {
                        forget_ms_base(engine, id)?;
                        engine.query_store.after_drop(id);
                    }
                    engine.query_store.after_create(&cat_guard, &rep.db_name);
                }
                // O acesso passa a ser o do banco restaurado (STANDBY é READ_ONLY), não o do que estava no lugar dele.
                if let Some(d) = cat_guard.get_database(&rep.db_name) {
                    let access = cassql_admin::DbAccess { read_only: d.is_read_only, user_access: d.user_access.clone(), collation: None };
                    engine.admin.lock().unwrap().set_db_access(&d.name, access);
                }
                if !before.contains(&rep.db_name.to_lowercase()) {
                    claim_database_name(engine, session, &rep.db_name)?;
                } else {
                    settle_permissions(engine, &cat_guard, &rep.db_name, &owners, out)?;
                }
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

            if let Some(step) = stats {
                let mut p = step;
                while p <= 100 {
                    out.push_info(format!("{} percent processed.", p));
                    p += step;
                }
            }
            for warning in &report.warnings {
                out.push_info(format!("Aviso: {warning}"));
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

    /// Usuários e permissões acompanham o banco renomeado, e um banco novo com o nome antigo não os herda.
    #[test]
    fn corr_renomear_banco_leva_usuarios_e_permissoes() {
        let dir = temp_engine_dir("rename_sec");
        let mut e = Engine::open(dir.clone()).unwrap();
        for sql in ["CREATE LOGIN lg WITH PASSWORD='Abc12345!x'", "CREATE DATABASE antigo", "USE antigo", "CREATE TABLE t(id int)",
            "CREATE USER us FOR LOGIN lg", "GRANT SELECT ON t TO us", "USE master", "ALTER DATABASE antigo MODIFY NAME = novo", "CREATE DATABASE antigo"] {
            e.execute(sql).unwrap();
        }
        let count = |e: &mut Engine, db: &str| e.execute(&format!("USE {db}; SELECT COUNT(*) FROM sys.database_principals WHERE name = 'us'")).unwrap().rows[0][0].clone();
        assert_eq!((count(&mut e, "novo"), count(&mut e, "antigo")), ("1".into(), "0".into()));
        let mut lg = e.new_session();
        lg.login_name = "lg".into();
        e.execute_in_session_strict(&mut lg, "USE novo").unwrap();
        e.execute_in_session_strict(&mut lg, "SELECT COUNT(*) FROM t").unwrap();
        assert!(e.execute_in_session_strict(&mut lg, "USE antigo").is_err());
        e.close_session(&mut lg);
        drop(e);
        let mut e = Engine::open(dir.clone()).unwrap();
        assert_eq!((count(&mut e, "novo"), count(&mut e, "antigo")), ("1".into(), "0".into()));

        // Sobra de versão anterior: a segurança ficou no nome antigo, sem banco. O banco criado com ele começa limpo.
        e.execute("USE master; DROP DATABASE antigo").unwrap();
        e.auth.rename_database_security("novo", "antigo", 0).unwrap();
        e.execute("CREATE DATABASE antigo").unwrap();
        assert_eq!(count(&mut e, "antigo"), "0");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `sp_rename` e as outras procedures de sistema que mudam algo pedem permissão a quem chama. Antes qualquer login as usava.
    #[test]
    fn corr_procedures_de_sistema_conferem_permissao() {
        let dir = temp_engine_dir("sp_perm");
        let mut e = Engine::open(dir.clone()).unwrap();
        for sql in ["CREATE LOGIN lg WITH PASSWORD='Abc12345!x'", "CREATE LOGIN dd WITH PASSWORD='Abc12345!x'", "CREATE DATABASE b", "USE b",
            "CREATE SCHEMA s2", "CREATE TABLE t(id int NOT NULL, v int NULL CONSTRAINT df DEFAULT 1)", "CREATE INDEX ix ON t(v)",
            "CREATE TRIGGER tg ON t AFTER INSERT AS SELECT 1", "CREATE VIEW vw AS SELECT 1 AS x", "CREATE PROCEDURE pr AS SELECT 1", "CREATE PROCEDURE minha AS SELECT 1",
            "CREATE TABLE meu(id int NOT NULL, v int NULL CONSTRAINT df2 DEFAULT 1)", "CREATE TRIGGER tg2 ON meu AFTER INSERT AS SELECT 1",
            "CREATE USER us FOR LOGIN lg", "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO us", "GRANT ALTER ON meu TO us", "GRANT ALTER ON minha TO us",
            "CREATE USER dd FOR LOGIN dd", "ALTER ROLE db_ddladmin ADD MEMBER dd"] {
            e.execute(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        let entrar = |login: &str| {
            let mut s = e.new_session();
            s.login_name = login.into();
            e.execute_in_session_strict(&mut s, "USE b").unwrap();
            s
        };
        let (mut lg, mut dd) = (entrar("lg"), entrar("dd"));
        let numero = |s: &mut SessionState, sql: &str| match e.execute_in_session_strict(s, sql) {
            Ok(_) => 0,
            Err(CasError::Sql { number, .. }) => number,
            Err(erro) => panic!("{sql}: {erro}"),
        };
        let recusados = ["EXEC sp_rename 'df', 'df9'", "EXEC sp_rename 't.ix', 'ix9', 'INDEX'", "EXEC sp_rename 't.v', 'v9', 'COLUMN'",
            "EXEC sp_rename 'tg', 'tg9'", "EXEC sp_rename 'vw', 'vw9'", "EXEC sp_rename 'pr', 'pr9'", "EXEC sp_rename 't', 't9'",
            "EXEC sp_addmessage 50123, 16, 'x'", "EXEC sp_dropmessage 50123", "EXEC sp_addumpdevice 'disk', 'dv', 'dv.bak'",
            "EXEC sp_dropdevice 'dv'", "EXEC sp_delete_backuphistory '2020-01-01'", "EXEC sp_delete_database_backuphistory 'b'"];
        let mut errados = Vec::new();
        for sql in recusados.into_iter().chain(["EXEC sp_rename 'naoexiste', 'y'"]) {
            let n = numero(&mut lg, sql);
            if n != 15247 { errados.push((sql, n)); }
        }
        let n = numero(&mut lg, "EXEC sp_renamedb 'b', 'b9'");
        if n != 5011 { errados.push(("sp_renamedb", n)); }
        assert!(errados.is_empty(), "sem permissão: {errados:?}");
        // ALTER na tabela basta para ela, para a coluna, o gatilho e a restrição dela, mas não para levá-la a outro schema.
        assert_ne!(numero(&mut lg, "EXEC sp_rename 'meu', 's2.meu'"), 0);
        for sql in ["EXEC sp_rename 'meu.v', 'v2', 'COLUMN'", "EXEC sp_rename 'tg2', 'tg3'", "EXEC sp_rename 'df2', 'df3'",
            // Parâmetros por nome, em qualquer ordem. Fora das tabelas o ponto faz parte do nome novo, e não cita outro schema.
            "EXEC sp_rename @newname = 'meu2', @objname = 'meu'", "EXEC sp_rename 'minha', 's2.minha'"] {
            assert_eq!(numero(&mut lg, sql), 0, "{sql}");
        }
        assert_eq!(numero(&mut lg, "EXEC sp_rename @objname = 'meu2'"), 201);
        assert_eq!(numero(&mut dd, "EXEC sp_rename 'vw', 'vw2'; EXEC sp_rename 'vw2', 'vw'"), 0);
        // Nada mudou com as recusas: o sysadmin ainda acha cada nome.
        let mut sa = entrar("sa");
        for sql in recusados {
            assert_eq!(numero(&mut sa, sql), 0, "{sql}");
        }
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `ALTER` e `CREATE OR ALTER` mantêm o gatilho desativado, o id e as propriedades; recusado, o antigo fica.
    #[test]
    fn corr_alter_trigger_mantem_desativado() {
        let dir = temp_engine_dir("trigger_alter");
        let mut e = Engine::open(dir.clone()).unwrap();
        let mut rodar = |sql: &str| e.execute(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        rodar("CREATE TABLE dbo.t(id int)");
        rodar("CREATE TABLE dbo.log(id int)");
        rodar("CREATE TRIGGER dbo.tr ON dbo.t AFTER INSERT AS INSERT dbo.log VALUES (1)");
        rodar("DISABLE TRIGGER dbo.tr ON dbo.t");
        rodar("EXEC sp_addextendedproperty 'Desc', 'x', 'SCHEMA', 'dbo', 'TABLE', 'tr'");
        let estado = "SELECT object_id, create_date, CAST(is_disabled AS INT) FROM sys.triggers WHERE name = 'tr'";
        let antes = rodar(estado).rows;
        rodar("ALTER TRIGGER dbo.tr ON dbo.t AFTER INSERT AS INSERT dbo.log VALUES (2)");
        rodar("CREATE OR ALTER TRIGGER dbo.tr ON dbo.t AFTER INSERT AS INSERT dbo.log VALUES (3)");
        assert!(e.execute("ALTER TRIGGER dbo.tr ON dbo.nao_existe AFTER INSERT AS INSERT dbo.log VALUES (4)").is_err());
        assert_eq!(e.execute(estado).unwrap().rows, antes);
        assert_eq!(e.execute("SELECT COUNT(*) FROM sys.extended_properties WHERE major_id = OBJECT_ID('dbo.tr')").unwrap().rows[0][0], "1");
        e.execute("INSERT dbo.t VALUES (1)").unwrap();
        assert_eq!(e.execute("SELECT COUNT(*) FROM dbo.log").unwrap().rows[0][0], "0");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `ALTER` em outra tabela ou de gatilho ausente é recusado com o erro do SQL Server, sem mudar nada.
    #[test]
    fn corr_alter_trigger_alvo_errado_ou_ausente() {
        let dir = temp_engine_dir("trigger_alvo");
        let e = Engine::open(dir.clone()).unwrap();
        let mut sessao = e.new_session();
        for sql in ["CREATE TABLE dbo.ga(id int)", "CREATE TABLE dbo.gb(id int)",
            "CREATE TRIGGER dbo.tr1 ON dbo.ga AFTER INSERT AS SELECT 1"] {
            e.execute_in_session_strict(&mut sessao, sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        for verbo in ["ALTER", "CREATE OR ALTER"] {
            let sql = format!("{verbo} TRIGGER dbo.tr1 ON dbo.gb AFTER INSERT AS SELECT 2");
            let erro = e.execute_in_session_strict(&mut sessao, &sql).unwrap_err();
            let (numero, _, nivel, _) = classify_error(&erro);
            assert_eq!((numero, nivel), (2110, 15), "{erro}");
        }
        let erro = e.execute_in_session_strict(&mut sessao, "ALTER TRIGGER dbo.ausente ON dbo.ga AFTER INSERT AS SELECT 3").unwrap_err();
        let erro = exec_error_from(&mut sessao, &erro);
        assert_eq!((erro.number, erro.severity, erro.state), (208, 16, 6));
        for (verbo, gatilho) in [("ALTER", "tr1"), ("CREATE OR ALTER", "tr1"), ("ALTER", "ausente"), ("CREATE", "tr9")] {
            let sql = format!("{verbo} TRIGGER dbo.{gatilho} ON dbo.naoha AFTER INSERT AS SELECT 4");
            let erro = e.execute_in_session_strict(&mut sessao, &sql).unwrap_err();
            let (numero, estado, nivel, _) = classify_error(&erro);
            assert_eq!((numero, nivel, estado), (8197, 16, 4), "{sql}: {erro}");
        }
        let rows = e.execute_in_session_strict(&mut sessao, "SELECT name, OBJECT_NAME(parent_id) FROM sys.triggers").unwrap().rows;
        assert_eq!(rows, [["tr1", "ga"]]);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A descrição segue a coluna, some com o objeto, volta no ROLLBACK e sobrevive ao ALTER.
    #[test]
    fn corr_propriedades_seguem_coluna_e_objeto() {
        let dir = temp_engine_dir("props_objeto");
        let mut e = Engine::open(dir.clone()).unwrap();
        let mut rodar = |sql: &str| e.execute(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        rodar("CREATE SCHEMA app");
        rodar("CREATE TABLE dbo.t(a int, b int, c int)");
        rodar("CREATE VIEW dbo.v AS SELECT 1 AS x");
        rodar("CREATE PROCEDURE dbo.p AS SELECT 1");
        rodar("CREATE FUNCTION dbo.f() RETURNS int AS BEGIN RETURN 1 END");
        for col in ["a", "b", "c"] {
            rodar(&format!("EXEC sp_addextendedproperty 'Desc', '{col}', 'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', '{col}'"));
        }
        for (tipo, nome) in [("VIEW", "v"), ("PROCEDURE", "p"), ("FUNCTION", "f")] {
            rodar(&format!("EXEC sp_addextendedproperty 'Desc', '{nome}', 'SCHEMA', 'dbo', '{tipo}', '{nome}'"));
        }
        rodar("EXEC sp_addextendedproperty 'Desc', 's', 'SCHEMA', 'app'");
        let todas = "SELECT class, major_id, minor_id, CAST(value AS varchar(10)) FROM sys.extended_properties ORDER BY class, major_id, minor_id";
        let antes = rodar(todas).rows;

        let ids = "SELECT OBJECT_ID('dbo.v'), OBJECT_ID('dbo.p'), OBJECT_ID('dbo.f')";
        let ids_antes = rodar(ids).rows;
        rodar("ALTER VIEW dbo.v AS SELECT 2 AS x");
        rodar("CREATE OR ALTER PROCEDURE dbo.p AS SELECT 2");
        rodar("ALTER FUNCTION dbo.f() RETURNS int AS BEGIN RETURN 2 END");
        assert_eq!(rodar(ids).rows, ids_antes);
        assert_eq!(rodar(todas).rows, antes);

        let drops = ["ALTER TABLE dbo.t DROP COLUMN b", "DROP TABLE dbo.t", "DROP VIEW dbo.v", "DROP PROCEDURE dbo.p",
            "DROP FUNCTION dbo.f", "DROP SCHEMA app"];
        for sql in drops {
            rodar("BEGIN TRANSACTION");
            rodar(sql);
            assert_ne!(rodar(todas).rows, antes, "{sql}");
            rodar("ROLLBACK");
            assert_eq!(rodar(todas).rows, antes, "{sql}");
        }

        rodar(drops[0]);
        let colunas = "SELECT minor_id, CAST(value AS varchar(10)) FROM sys.extended_properties WHERE major_id = OBJECT_ID('dbo.t') ORDER BY minor_id";
        assert_eq!(rodar(colunas).rows, [["1", "a"], ["2", "c"]]);
        for sql in &drops[1..] {
            rodar(sql);
        }
        assert_eq!(rodar("SELECT COUNT(*) FROM sys.extended_properties").rows[0][0], "0");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_rename_mantem_id_e_propriedades() {
        let dir = temp_engine_dir("rename_props");
        let e = Engine::open(dir.clone()).unwrap();
        let mut sessao = e.new_session();
        let mut rodar = |sql: &str| e.execute_in_session_strict(&mut sessao, sql);
        for sql in ["CREATE SCHEMA app", "CREATE TABLE dbo.t(a int, b int)",
            "CREATE VIEW dbo.v AS SELECT 1 AS v", "CREATE PROCEDURE dbo.p AS SELECT 1",
            "CREATE FUNCTION dbo.f() RETURNS int AS BEGIN RETURN 1 END",
            "CREATE TRIGGER dbo.tr ON dbo.t AFTER INSERT AS SELECT 1", "DISABLE TRIGGER dbo.tr ON dbo.t",
            "EXEC sp_addextendedproperty 'Desc', 'b', 'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', 'b'"] {
            rodar(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        for (tipo, nome) in [("TABLE", "t"), ("VIEW", "v"), ("PROCEDURE", "p"), ("FUNCTION", "f"), ("TRIGGER", "tr")] {
            rodar(&format!("EXEC sp_addextendedproperty 'Desc', '{nome}', 'SCHEMA', 'dbo', '{tipo}', '{nome}'")).unwrap();
        }
        let props = "SELECT major_id, minor_id, CAST(value AS varchar(10)) FROM sys.extended_properties ORDER BY major_id, minor_id";
        let objetos = "SELECT name, object_id, create_date FROM sys.objects WHERE LOWER(name) IN ('t', 'v', 'p', 'f', 'tr', 'v2', 'p2', 'f2', 'tr2', 't2') ORDER BY object_id";
        let modulos = "SELECT object_id, definition FROM sys.sql_modules ORDER BY object_id";
        let gatilho = "SELECT object_id, parent_id, CAST(is_disabled AS INT) FROM sys.triggers";
        let props_antes = rodar(props).unwrap().rows;
        assert_eq!(props_antes.len(), 6);
        let objetos_antes = rodar(objetos).unwrap().rows;
        let modulos_antes = rodar(modulos).unwrap().rows;
        let gatilho_antes = rodar(gatilho).unwrap().rows;
        assert_eq!(gatilho_antes[0][2], "1");

        for (nome, novo) in [("v", "v2"), ("p", "p2"), ("f", "f2"), ("tr", "tr2")] {
            rodar("BEGIN TRANSACTION").unwrap();
            let erro = rodar(&format!("EXEC sp_rename 'dbo.{nome}', 't'")).unwrap_err();
            assert!(matches!(erro, CasError::Sql { number: 15335, .. }), "{erro}");
            assert_eq!(rodar(objetos).unwrap().rows, objetos_antes);
            assert_eq!(rodar(props).unwrap().rows, props_antes);
            rodar(&format!("EXEC sp_rename 'dbo.{nome}', '{novo}'")).unwrap();
            let maiusculo = novo.to_ascii_uppercase();
            rodar(&format!("EXEC sp_rename 'dbo.{novo}', '{maiusculo}'")).unwrap();
            let mut esperados = objetos_antes.clone();
            let objeto = esperados.iter_mut().find(|row| row[0] == nome).unwrap();
            objeto[0] = maiusculo.clone();
            let id = objeto[1].clone();
            assert_eq!(rodar(objetos).unwrap().rows, esperados);
            let definicoes = rodar(modulos).unwrap().rows;
            let definicao = &definicoes.iter().find(|row| row[0] == id).unwrap()[1];
            assert!(definicao.contains(&format!("dbo.[{maiusculo}]")) || definicao.contains(&format!("[dbo].[{maiusculo}]")), "{definicao}");
            assert_eq!(rodar(props).unwrap().rows, props_antes);
            assert_eq!(rodar(gatilho).unwrap().rows, gatilho_antes);
            if nome == "v" {
                assert_eq!(rodar("SELECT v FROM dbo.V2").unwrap().rows, [["1"]]);
            }
            rodar("ROLLBACK").unwrap();
            assert_eq!(rodar(objetos).unwrap().rows, objetos_antes);
            assert_eq!(rodar(modulos).unwrap().rows, modulos_antes);
            assert_eq!(rodar(props).unwrap().rows, props_antes);
        }

        let id_tabela = rodar("SELECT OBJECT_ID('dbo.t')").unwrap().rows;
        for sql in ["EXEC sp_rename 'dbo.t.b', 'c', 'COLUMN'", "EXEC sp_rename 'dbo.t', 't2'", "ALTER SCHEMA app TRANSFER dbo.t2"] {
            rodar(sql).unwrap();
            assert_eq!(rodar(props).unwrap().rows, props_antes);
        }
        assert_eq!(rodar("SELECT OBJECT_ID('app.t2')").unwrap().rows, id_tabela);
        assert_eq!(rodar("SELECT name FROM sys.columns WHERE object_id = OBJECT_ID('app.t2') AND column_id = 2").unwrap().rows, [["c"]]);

        let trava = dir.join("catalog_meta.json.tmp");
        rodar("BEGIN TRANSACTION").unwrap();
        std::fs::create_dir(&trava).unwrap();
        let falhou = rodar("ALTER TABLE app.t2 DROP COLUMN a").is_err();
        std::fs::remove_dir(trava).unwrap();
        assert!(falhou);
        assert_eq!(rodar(props).unwrap().rows, props_antes);
        rodar("ROLLBACK").unwrap();
        assert_eq!(rodar(props).unwrap().rows, props_antes);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_mover_visao_mantem_gatilho_instead_of() {
        let dir = temp_engine_dir("mover_visao_gatilho");
        let e = Engine::open(dir.clone()).unwrap();
        let mut sessao = e.new_session();
        let mut rodar = |sql: &str| e.execute_in_session_strict(&mut sessao, sql);
        for sql in ["CREATE SCHEMA app", "CREATE TABLE dbo.t (id int)", "CREATE TABLE dbo.diario (id int)",
            "CREATE VIEW dbo.v AS SELECT id FROM dbo.t",
            "CREATE TRIGGER dbo.anotar ON dbo.v INSTEAD OF INSERT AS INSERT dbo.diario SELECT id FROM inserted"] {
            rodar(sql).unwrap();
        }
        let trava = dir.join("catalog_meta.json.tmp");
        let consulta = "SELECT id FROM dbo.diario ORDER BY id";
        let mut esperados = Vec::new();
        for (ddl, origem, destino, valor) in [("EXEC sp_rename 'dbo.v', 'copia'", "dbo.v", "dbo.copia", 1),
            ("ALTER SCHEMA app TRANSFER dbo.copia", "dbo.copia", "app.copia", 4)] {
            std::fs::create_dir(&trava).unwrap();
            let erro = rodar(ddl);
            std::fs::remove_dir(&trava).unwrap();
            assert!(erro.is_err(), "{ddl}");
            rodar(&format!("INSERT {origem} VALUES ({valor})")).unwrap();
            esperados.push(vec![valor.to_string()]);
            assert_eq!(rodar(consulta).unwrap().rows, esperados);

            rodar("BEGIN TRAN").unwrap();
            rodar(ddl).unwrap();
            rodar(&format!("INSERT {destino} VALUES (99)")).unwrap();
            assert_eq!(rodar(consulta).unwrap().rows.last().unwrap(), &["99"]);
            rodar("ROLLBACK").unwrap();
            rodar(&format!("INSERT {origem} VALUES ({})", valor + 1)).unwrap();
            esperados.push(vec![(valor + 1).to_string()]);
            assert_eq!(rodar(consulta).unwrap().rows, esperados);

            rodar(ddl).unwrap();
            rodar(&format!("INSERT {destino} VALUES ({})", valor + 2)).unwrap();
            esperados.push(vec![(valor + 2).to_string()]);
            assert_eq!(rodar(consulta).unwrap().rows, esperados);
        }
        assert_eq!(rodar("SELECT COUNT(*) FROM dbo.t").unwrap().rows, [["0"]]);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_drop_view_remove_gatilhos_com_propriedades_e_permissoes() {
        let dir = temp_engine_dir("drop_visao_gatilhos");
        let e = Engine::open(dir.clone()).unwrap();
        let mut sessao = e.new_session();
        let mut rodar = |sql: &str| e.execute_in_session_strict(&mut sessao, sql);
        for sql in ["CREATE TABLE dbo.t (id int)", "CREATE TABLE dbo.diario (id int)", "CREATE VIEW dbo.v AS SELECT id FROM dbo.t",
            "CREATE TRIGGER dbo.anotar ON dbo.v INSTEAD OF INSERT AS INSERT dbo.diario SELECT id FROM inserted",
            "CREATE TRIGGER dbo.editar ON dbo.v INSTEAD OF UPDATE AS SELECT 1",
            "ALTER VIEW dbo.v AS SELECT id FROM dbo.t", "CREATE OR ALTER VIEW dbo.v AS SELECT id FROM dbo.t",
            "CREATE USER leitor WITHOUT LOGIN", "GRANT SELECT ON dbo.v TO leitor",
            "EXEC sp_addextendedproperty 'Desc', 'v', 'SCHEMA', 'dbo', 'VIEW', 'v'",
            "EXEC sp_addextendedproperty 'Desc', 'a', 'SCHEMA', 'dbo', 'TRIGGER', 'anotar'",
            "EXEC sp_addextendedproperty 'Desc', 'e', 'SCHEMA', 'dbo', 'TRIGGER', 'editar'"] {
            rodar(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        e.auth.grant("master", "leitor", Some("dbo.anotar"), cassql_auth::Permission::Control, false).unwrap();
        let permissoes = || ["dbo.v", "dbo.anotar"].map(|nome| e.auth.has_permissions("master", PermClass::Object, nome));
        let props = "SELECT major_id, CAST(value AS varchar(10)) FROM sys.extended_properties ORDER BY major_id";
        let gatilhos = "SELECT name, object_id FROM sys.triggers ORDER BY object_id";
        let visao = "SELECT OBJECT_ID('dbo.v')";
        let antes = rodar(props).unwrap().rows;
        let ids = rodar(gatilhos).unwrap().rows;
        let id_visao = rodar(visao).unwrap().rows;
        assert_eq!(antes.len(), 3);
        assert_eq!(ids.len(), 2);
        assert_eq!(permissoes(), [true; 2]);

        let trava = dir.join("catalog_meta.json.tmp");
        std::fs::create_dir(&trava).unwrap();
        let erro = rodar("DROP VIEW dbo.v");
        std::fs::remove_dir(&trava).unwrap();
        assert!(erro.is_err());
        assert_eq!(rodar(gatilhos).unwrap().rows, ids);
        assert_eq!(rodar(props).unwrap().rows, antes);
        assert_eq!(rodar(visao).unwrap().rows, id_visao);
        assert_eq!(permissoes(), [true; 2]);

        rodar("BEGIN TRAN; DROP VIEW dbo.v").unwrap();
        assert!(rodar(gatilhos).unwrap().rows.is_empty());
        assert!(rodar(props).unwrap().rows.is_empty());
        assert_eq!(permissoes(), [false; 2]);
        rodar("ROLLBACK; INSERT dbo.v VALUES (1)").unwrap();
        assert_eq!(rodar("SELECT id FROM dbo.diario").unwrap().rows, [["1"]]);
        assert_eq!(rodar(gatilhos).unwrap().rows, ids);
        assert_eq!(rodar(props).unwrap().rows, antes);
        assert_eq!(permissoes(), [true; 2]);
        rodar("DROP VIEW dbo.v").unwrap();
        rodar("CREATE VIEW dbo.v AS SELECT id FROM dbo.t").unwrap();
        assert!(rodar(gatilhos).unwrap().rows.is_empty());
        assert!(rodar(props).unwrap().rows.is_empty());
        assert_eq!(permissoes(), [false; 2]);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_criar_visao_nao_reativa_gatilho_orfao_de_catalogo_antigo() {
        let dir = temp_engine_dir("orfao_visao_gatilho");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE TABLE dbo.t (id int); CREATE TABLE dbo.diario (id int)").unwrap();
        e.execute("CREATE VIEW dbo.v AS SELECT id FROM dbo.t").unwrap();
        e.execute("CREATE TRIGGER dbo.anotar ON dbo.v INSTEAD OF INSERT AS INSERT dbo.diario SELECT id FROM inserted").unwrap();
        e.execute("EXEC sp_addextendedproperty 'Desc', 'a', 'SCHEMA', 'dbo', 'TRIGGER', 'anotar'").unwrap();
        drop(e);

        let arquivo = dir.join("catalog_meta.json");
        let mut catalogo: serde_json::Value = serde_json::from_slice(&std::fs::read(&arquivo).unwrap()).unwrap();
        assert!(catalogo["views"].as_object_mut().unwrap().remove("master.dbo.v").is_some());
        std::fs::write(&arquivo, serde_json::to_vec(&catalogo).unwrap()).unwrap();

        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE VIEW dbo.v AS SELECT id FROM dbo.t").unwrap();
        e.execute("INSERT dbo.v VALUES (1)").unwrap();
        assert!(e.execute("SELECT id FROM dbo.diario").unwrap().rows.is_empty());
        assert_eq!(e.execute("SELECT id FROM dbo.t").unwrap().rows, [["1"]]);
        assert_eq!(e.execute("SELECT COUNT(*) FROM sys.triggers").unwrap().rows, [["0"]]);
        assert_eq!(e.execute("SELECT COUNT(*) FROM sys.extended_properties").unwrap().rows, [["0"]]);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// O backup cifrado volta com o certificado citado nele; sem o certificado, nada muda no banco.
    #[test]
    fn corr_backup_cifrado_e_restaurado() {
        let dir = temp_engine_dir("bak_cifrado");
        let mut e = Engine::open(dir.clone()).unwrap();
        let (full, log) = (dir.join("c.bak").display().to_string(), dir.join("c.trn").display().to_string());
        let cifra = "ENCRYPTION (ALGORITHM = AES_256, SERVER CERTIFICATE = ce)";
        for sql in ["CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'", "CREATE DATABASE c",
            "CREATE TABLE c.dbo.t(id int, p varchar(40)); INSERT c.dbo.t VALUES (1, 'marcadora')",
            &format!("BACKUP DATABASE c TO DISK = '{full}' WITH {cifra}"), "INSERT c.dbo.t VALUES (2, 'marcadora')",
            &format!("BACKUP LOG c TO DISK = '{log}' WITH {cifra}"), "DROP DATABASE c"] {
            e.execute(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        assert!(!std::fs::read(&full).unwrap().windows(9).any(|b| b == b"marcadora"));
        let linhas = |e: &mut Engine| e.execute("SELECT COUNT(*) FROM c.dbo.t WHERE p = 'marcadora'").unwrap().rows[0][0].clone();
        e.execute(&format!("RESTORE DATABASE c FROM DISK = '{full}'")).unwrap();
        assert_eq!(linhas(&mut e), "1");
        e.execute(&format!("RESTORE DATABASE c FROM DISK = '{full}' WITH REPLACE, NORECOVERY")).unwrap();
        e.execute(&format!("RESTORE LOG c FROM DISK = '{log}'")).unwrap();
        assert_eq!(linhas(&mut e), "2");
        e.execute("DROP CERTIFICATE ce").unwrap();
        let erro = e.execute(&format!("RESTORE DATABASE c FROM DISK = '{full}' WITH REPLACE")).unwrap_err();
        assert!(matches!(erro, CasError::Sql { number: 33111, .. }), "{erro}");
        assert_eq!(linhas(&mut e), "2");
        // Certificado recriado com o mesmo nome tem outra chave.
        e.execute("CREATE CERTIFICATE ce WITH SUBJECT='x'").unwrap();
        assert!(e.execute(&format!("RESTORE DATABASE c FROM DISK = '{full}' WITH REPLACE")).is_err());
        assert_eq!(linhas(&mut e), "2");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Tipos e propriedades estendidas vão no backup completo e no de log, com outro nome de banco e com `REPLACE`.
    #[test]
    fn corr_backup_leva_tipos_e_propriedades() {
        let dir = temp_engine_dir("bak_tipos");
        let mut e = Engine::open(dir.clone()).unwrap();
        let (full, log) = (dir.join("c.bak").display().to_string(), dir.join("c.trn").display().to_string());
        let mut rodar = |sql: &str| e.execute(sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        for sql in ["CREATE DATABASE c", "USE c", "CREATE SCHEMA app", "CREATE TABLE dbo.t(id int)", "CREATE TYPE dbo.codigo FROM varchar(10) NOT NULL",
            "CREATE TYPE dbo.lista AS TABLE (id int)", "CREATE PROCEDURE dbo.p @l dbo.lista READONLY AS SELECT COUNT(*) FROM @l",
            "EXEC sp_addextendedproperty 'Desc', 'tabela', 'SCHEMA', 'dbo', 'TABLE', 't'",
            "EXEC sp_addextendedproperty 'Desc', 'coluna', 'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', 'id'",
            "EXEC sp_addextendedproperty 'Desc', 'schema', 'SCHEMA', 'app'"] {
            rodar(sql);
        }
        rodar(&format!("BACKUP DATABASE c TO DISK = '{full}'"));
        rodar("CREATE TYPE dbo.depois FROM int");
        rodar("EXEC sp_addextendedproperty 'Depois', 'log'");
        rodar(&format!("BACKUP LOG c TO DISK = '{log}'"));
        rodar("USE master");
        let consulta = "SELECT COUNT(*) FROM sys.extended_properties p WHERE (class = 1 AND major_id = OBJECT_ID('dbo.t')) \
            OR (class = 3 AND major_id = SCHEMA_ID('app'))";
        for replace in ["", " WITH REPLACE"] {
            rodar(&format!("RESTORE DATABASE d FROM DISK = '{full}'{replace}"));
            rodar("USE d");
            assert_eq!(rodar(consulta).rows[0][0], "3");
            assert_eq!(rodar("DECLARE @l dbo.lista; INSERT @l VALUES (1); EXEC dbo.p @l").rows[0][0], "1");
            assert_eq!(rodar("SELECT COUNT(*) FROM sys.types WHERE name IN ('codigo', 'lista', 'depois')").rows[0][0], "2");
            rodar("USE master");
        }
        rodar(&format!("RESTORE DATABASE d FROM DISK = '{full}' WITH REPLACE, NORECOVERY"));
        rodar(&format!("RESTORE LOG d FROM DISK = '{log}'"));
        rodar("USE d");
        assert_eq!(rodar("SELECT COUNT(*) FROM sys.types WHERE name IN ('codigo', 'lista', 'depois')").rows[0][0], "3");
        assert_eq!(rodar("SELECT COUNT(*) FROM sys.extended_properties").rows[0][0], "4");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Backup cortado depois dos dados: o VERIFYONLY recusa; o RESTORE avisa e segue, porque pode ser o único que existe.
    #[test]
    fn corr_backup_sem_o_fim_e_acusado() {
        let dir = temp_engine_dir("bak_cortado");
        let mut e = Engine::open(dir.clone()).unwrap();
        let bak = dir.join("c.bak");
        let em = bak.display().to_string();
        for sql in ["CREATE DATABASE c".to_string(), "CREATE TABLE c.dbo.t(id int); INSERT c.dbo.t VALUES (1), (2)".into(),
            format!("BACKUP DATABASE c TO DISK = '{em}' WITH CHECKSUM"), format!("RESTORE VERIFYONLY FROM DISK = '{em}' WITH CHECKSUM"), "DROP DATABASE c".into()] {
            e.execute(&sql).unwrap_or_else(|erro| panic!("{sql}: {erro}"));
        }
        let inteiro = std::fs::read(&bak).unwrap();
        let restaurar = |e: &mut Engine| {
            let r = e.execute(&format!("RESTORE DATABASE c FROM DISK = '{em}'")).unwrap();
            assert_eq!(e.execute("SELECT COUNT(*) FROM c.dbo.t").unwrap().rows[0][0], "2");
            e.execute("DROP DATABASE c").unwrap();
            r.info_messages.iter().any(|m| m.contains("incomplete"))
        };
        assert!(!restaurar(&mut e));
        for fim in [&b"EOTM"[..], b"ESET"] {
            let corte = inteiro.windows(4).rposition(|b| b == fim).unwrap();
            std::fs::write(&bak, &inteiro[..corte]).unwrap();
            for opcao in ["", " WITH CHECKSUM"] {
                assert!(e.execute(&format!("RESTORE VERIFYONLY FROM DISK = '{em}'{opcao}")).is_err(), "{opcao}");
            }
            assert!(restaurar(&mut e));
        }
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_nome_com_colchete_e_ponto() {
        let dir = temp_engine_dir("nome_colchete");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE DATABASE outro").unwrap();
        for nome in ["[a]]b]", "[a.b]", "[com espaço]"] {
            e.execute(&format!("CREATE PROCEDURE dbo.{nome} AS SELECT 7 AS n")).unwrap();
            for sql in [format!("EXEC {nome}"), format!("EXEC dbo.{nome}"), format!("USE outro; EXEC master.dbo.{nome}"), format!("USE master; DECLARE @p nvarchar(50) = N'dbo.{nome}'; EXEC @p")] {
                assert_eq!(e.execute(&sql).unwrap_or_else(|erro| panic!("{sql}: {erro}")).rows[0][0], "7", "{sql}");
            }
            assert_ne!(e.execute(&format!("SELECT OBJECT_ID(N'dbo.{nome}')")).unwrap().rows[0][0], "NULL", "{nome}");
        }
        e.execute("CREATE TABLE #t (a int)").unwrap();
        assert_ne!(e.execute("SELECT OBJECT_ID('tempdb..[#t]')").unwrap().rows[0][0], "NULL");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_rowversion_muda_a_cada_gravacao() {
        let dir = temp_engine_dir("rowversion");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE TABLE p (id int PRIMARY KEY); CREATE TABLE t (id int PRIMARY KEY, a int, p int REFERENCES p(id) ON UPDATE CASCADE, v rowversion NOT NULL)").unwrap();
        e.execute("INSERT p VALUES (1), (2); INSERT t (id, a, p) VALUES (1, 1, 1), (2, 1, 2); INSERT t VALUES (3, 1, NULL, DEFAULT)").unwrap();
        let ver = |e: &mut Engine| -> Vec<String> { e.execute("SELECT v FROM t ORDER BY id").unwrap().rows.into_iter().map(|r| r[0].clone()).collect() };
        let a = ver(&mut e);
        assert!(a[0] < a[1] && a[1] < a[2], "{a:?}");
        e.execute("UPDATE t SET a = 1 WHERE id = 1").unwrap();
        e.execute("MERGE t USING (SELECT 3 AS id) s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 5;").unwrap();
        e.execute("UPDATE p SET id = 9 WHERE id = 2").unwrap();
        let b = ver(&mut e);
        assert!(b.iter().zip(&a).all(|(novo, velho)| novo > velho), "{a:?} {b:?}");
        assert!(matches!(e.execute("INSERT t VALUES (4, 1, NULL, 0x01)"), Err(CasError::Sql { number: 273, .. })));
        assert!(matches!(e.execute("UPDATE t SET v = 0x01"), Err(CasError::Sql { number: 272, .. })));
        e.execute("ALTER TABLE p ADD w rowversion").unwrap();
        assert_eq!(e.execute("SELECT COUNT(DISTINCT w) FROM p").unwrap().rows[0][0], "2");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_agent_so_para_sysadmin() {
        let dir = temp_engine_dir("agent_perm");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE LOGIN lg WITH PASSWORD='Abc12345!x'").unwrap();
        e.execute("EXEC msdb.dbo.sp_add_job @job_name='j'; EXEC msdb.dbo.sp_add_jobstep @job_name='j', @step_name='s', @command='CREATE TABLE feito(id int)'").unwrap();
        let mut lg = e.new_session();
        lg.login_name = "lg".into();
        for sql in ["EXEC msdb.dbo.sp_add_job @job_name='k'", "EXEC msdb.dbo.sp_update_jobstep @job_name='j', @step_id=1, @command='SELECT 1'",
            "EXEC msdb.dbo.sp_start_job @job_name='j'", "EXEC msdb.dbo.sp_help_job", "SELECT command FROM msdb.dbo.sysjobsteps"] {
            assert!(matches!(e.execute_in_session_strict(&mut lg, sql), Err(CasError::Sql { number: 229, .. })), "{sql}");
        }
        // Trabalho criado por login comum em versão anterior: não roda como `sa`.
        e.execute("EXEC msdb.dbo.sp_update_job @job_name='j', @owner_login_name='lg'; EXEC msdb.dbo.sp_start_job @job_name='j'").unwrap();
        assert!(e.execute("SELECT * FROM feito").is_err());
        e.execute("EXEC msdb.dbo.sp_update_job @job_name='j', @owner_login_name='sa'; EXEC msdb.dbo.sp_start_job @job_name='j'").unwrap();
        e.execute("SELECT * FROM feito").unwrap();
        e.close_session(&mut lg);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_drop_index_em_outra_caixa_remove_do_armazenamento() {
        let dir = temp_engine_dir("drop_index");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE TABLE t(id int); CREATE UNIQUE INDEX IX_a ON t(id); INSERT t VALUES (1)").unwrap();
        e.execute("DROP INDEX ix_A ON t").unwrap();
        e.execute("INSERT t VALUES (1)").unwrap();
        assert!(matches!(e.execute("DROP INDEX ix_a ON t"), Err(CasError::Sql { number: 3701, .. })));
        // Sobra deixada por versão anterior: só no armazenamento.
        e.execute("DELETE t; CREATE UNIQUE INDEX IX_b ON t(id)").unwrap();
        e.catalog.lock().unwrap().drop_index_in_db("master", "dbo", "t", "ix_b").unwrap();
        e.execute("DROP INDEX ix_b ON t").unwrap();
        e.execute("INSERT t VALUES (1), (1)").unwrap();
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As chaves acompanham o banco renomeado e continuam decifrando; um banco novo não herda as do nome antigo.
    #[test]
    fn corr_chaves_acompanham_o_banco() {
        let dir = temp_engine_dir("keys_rename");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE DATABASE k1").unwrap();
        for sql in ["USE k1", "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'",
            "CREATE SYMMETRIC KEY sk WITH ALGORITHM = AES_256 ENCRYPTION BY CERTIFICATE ce", "OPEN SYMMETRIC KEY sk DECRYPTION BY CERTIFICATE ce",
            "CREATE TABLE seg(v varbinary(8000))", "INSERT seg SELECT ENCRYPTBYKEY(KEY_GUID('sk'), 'segredo')", "USE master",
            "ALTER DATABASE k1 MODIFY NAME = k2", "CREATE DATABASE k1"] {
            e.execute(sql).unwrap();
        }
        let certs = |e: &mut Engine, db: &str| e.execute(&format!("USE {db}; SELECT name FROM sys.certificates")).unwrap().rows.len();
        assert_eq!((certs(&mut e, "k2"), certs(&mut e, "k1")), (1, 0));
        let read = |e: &mut Engine| {
            e.execute("USE k2; OPEN MASTER KEY DECRYPTION BY PASSWORD='Chave!Forte2026x'; OPEN SYMMETRIC KEY sk DECRYPTION BY CERTIFICATE ce").unwrap();
            e.execute("SELECT CONVERT(varchar(20), DECRYPTBYKEY(v)) FROM seg").unwrap().rows[0][0].clone()
        };
        assert_eq!(read(&mut e), "segredo");
        e.execute("USE master; ALTER DATABASE k2 MODIFY NAME = k3; ALTER DATABASE k3 MODIFY NAME = k2").unwrap();
        assert_eq!(read(&mut e), "segredo");
        // Banco apagado e recriado também começa sem chaves.
        e.execute("USE k1; CREATE MASTER KEY ENCRYPTION BY PASSWORD='Outra!Forte2026x'; CREATE CERTIFICATE c1 WITH SUBJECT='y'").unwrap();
        e.execute("USE master; DROP DATABASE k1; CREATE DATABASE k1").unwrap();
        assert_eq!(certs(&mut e, "k1"), 0);
        e.execute("USE master").unwrap();
        drop(e);
        // Na reabertura o motor lê o que foi para o arquivo.
        let keys = cassql_crypto::KeyHierarchy::open(&dir, None).unwrap();
        keys.open_database_master_key("k2", "Chave!Forte2026x").unwrap();
        assert!(keys.decrypt_certificate_private_key("k2", "ce").is_ok() && keys.list_certificates("k1").is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corr_nome_do_default_na_coluna_e_preservado() {
        let dir = temp_engine_dir("df_nome");
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE TABLE t(id int, a int CONSTRAINT DF_Meu DEFAULT (7), b int DEFAULT 3)").unwrap();
        e.execute("INSERT t(id) VALUES (1)").unwrap();
        e.execute("ALTER TABLE t ADD c int NOT NULL CONSTRAINT DF_Outro DEFAULT (9)").unwrap();
        let names = |e: &mut Engine| e.execute("SELECT name, is_system_named FROM sys.default_constraints ORDER BY name").unwrap().rows;
        assert_eq!(names(&mut e), [["DF_Meu", "0"], ["DF_Outro", "0"], ["DF_t_b", "1"]]);
        e.execute("INSERT t(id) VALUES (2)").unwrap();
        assert_eq!(e.execute("SELECT a, b, c FROM t WHERE id = 2").unwrap().rows, [["7", "3", "9"]]);
        assert!(e.execute("ALTER TABLE t ADD d int CONSTRAINT DF_Meu DEFAULT 1").is_err());
        e.execute("ALTER TABLE t DROP CONSTRAINT DF_Meu").unwrap();
        e.execute("ALTER TABLE t DROP CONSTRAINT DF_Outro").unwrap();
        assert_eq!(names(&mut e), [["DF_t_b", "1"]]);
        e.execute("INSERT t(id, c) VALUES (3, 0)").unwrap();
        assert_eq!(e.execute("SELECT a FROM t WHERE id = 3").unwrap().rows[0][0], "NULL");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp_engine_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cassql_exec_test_{}_{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Leitores em paralelo com escritas sempre desfeitas: nenhuma leitura pode ver o que não foi confirmado.
    #[test]
    fn leitura_nao_ve_dado_nao_confirmado() {
        use std::sync::atomic::AtomicBool;

        let engine = Arc::new(Engine::open(temp_engine_dir("leitura_suja")).unwrap());
        let mut writer = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut writer, sql).unwrap(); };
        let rows = |first: i32| (first..first + 200).map(|id| format!("({id}, 0)")).collect::<Vec<_>>().join(", ");
        run("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL)");
        run(&format!("INSERT t VALUES {}", rows(1)));

        let stop = Arc::new(AtomicBool::new(false));
        let queries = [("índice", "SELECT v FROM t WHERE id = 1", 0), ("varredura", "SELECT COUNT(*) FROM t WHERE v = 0", 200)];
        let readers: Vec<_> = queries.into_iter().cycle().take(6).map(|(kind, sql, expected)| {
            let (engine, stop) = (engine.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut session = engine.new_session();
                let (mut dirty, mut total) = (0, 0);
                while !stop.load(Ordering::Relaxed) {
                    let result = engine.execute_in_session_strict(&mut session, sql).unwrap();
                    total += 1;
                    if result.typed_rows.first().map(|row| row[0].to_i64().unwrap()) != Some(expected) { dirty += 1; }
                }
                (kind, dirty, total)
            })
        }).collect();
        let insert = format!("INSERT t VALUES {}", rows(1001));
        for _ in 0..40 {
            for sql in ["UPDATE t SET v = -1 WHERE id = 1", insert.as_str(), "DELETE t WHERE id > 1", "TRUNCATE TABLE t"] {
                run("BEGIN TRANSACTION");
                run(sql);
                run("ROLLBACK");
            }
        }
        stop.store(true, Ordering::Relaxed);
        let seen: Vec<_> = readers.into_iter().map(|reader| reader.join().unwrap()).collect();
        assert!(seen.iter().all(|(_, _, total)| *total > 0));
        assert!(seen.iter().all(|(_, dirty, _)| *dirty == 0), "(caminho, leituras sujas, total): {seen:?}");
    }

    /// Executa `work` em `n` sessões ao mesmo tempo e devolve o resultado de cada uma.
    fn em_paralelo<T: Send + 'static>(
        engine: &Arc<Engine>,
        n: usize,
        work: impl Fn(&Engine, &mut SessionState, usize) -> T + Send + Sync + 'static,
    ) -> Vec<T> {
        let (work, start) = (Arc::new(work), Arc::new(std::sync::Barrier::new(n)));
        let threads: Vec<_> = (0..n).map(|i| {
            let (engine, work, start) = (engine.clone(), work.clone(), start.clone());
            std::thread::spawn(move || {
                let mut session = engine.new_session();
                start.wait();
                work(&engine, &mut session, i)
            })
        }).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    }

    fn inteiro(engine: &Engine, sql: &str) -> i64 {
        engine.execute_in_session_strict(&mut engine.new_session(), sql).unwrap().typed_rows[0][0].to_i64().unwrap()
    }

    /// Várias sessões somando 1 na mesma linha: o total é o número de UPDATEs confirmados. Os desfeitos não contam, e a
    /// linha que muda de lugar (texto crescendo) não é perdida nem alterada duas vezes.
    #[test]
    fn update_e_delete_nao_perdem_alteracao_concorrente() {
        let engine = Arc::new(Engine::open(temp_engine_dir("atualizacao_perdida")).unwrap());
        let mut setup = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut setup, sql).unwrap(); };
        run("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL, s varchar(8000) NOT NULL)");
        run("INSERT t VALUES (1, 0, ''), (2, 0, ''), (3, 0, ''), (4, 0, '')");
        run("CREATE TABLE f(k int NOT NULL)");
        run("INSERT f VALUES (3)");

        let cases = [
            (1, "UPDATE t SET v = v + 1 WHERE id = 1"),
            (2, "UPDATE t SET v = v + 1, s = REPLICATE('x', (v * 397) % 7000) WHERE id = 2"),
            (3, "UPDATE t SET v = t.v + 1 FROM t JOIN f ON f.k = t.id"),
        ];
        let mut wrong = Vec::new();
        for (id, sql) in cases {
            for undo in [false, true] {
                let before = inteiro(&engine, &format!("SELECT v FROM t WHERE id = {id}"));
                // Por sessão: (UPDATEs confirmados, vezes em que o UPDATE não achou a linha).
                let counts = em_paralelo(&engine, 8, move |engine, session, i| {
                    let (mut confirmed, mut missed) = (0, 0);
                    for n in 0..25 {
                        let rollback = undo && (n + i) % 3 == 0;
                        engine.execute_in_session_strict(session, "BEGIN TRANSACTION").unwrap();
                        let rows = engine.execute_in_session_strict(session, sql).unwrap().rows_affected as i64;
                        engine.execute_in_session_strict(session, if rollback { "ROLLBACK" } else { "COMMIT" }).unwrap();
                        missed += i64::from(rows != 1);
                        confirmed += if rollback { 0 } else { rows };
                    }
                    (confirmed, missed)
                });
                let confirmed: i64 = counts.iter().map(|c| c.0).sum();
                let missed: i64 = counts.iter().map(|c| c.1).sum();
                let total = inteiro(&engine, &format!("SELECT v FROM t WHERE id = {id}")) - before;
                if total != confirmed || missed != 0 { wrong.push((sql, undo, confirmed, total, missed)); }
            }
        }

        // Fila: cada linha é entregue a uma única sessão, e o TOP conta só o que foi excluído.
        run(&format!("CREATE TABLE q(id int NOT NULL); INSERT q VALUES {}",
            (0..120).map(|id| format!("({id})")).collect::<Vec<_>>().join(", ")));
        let taken: usize = em_paralelo(&engine, 6, |engine, session, _| {
            (0..20).map(|_| engine.execute_in_session_strict(session, "DELETE TOP (1) FROM q").unwrap().rows_affected).sum::<usize>()
        }).into_iter().sum();
        if (taken, inteiro(&engine, "SELECT COUNT(*) FROM q")) != (120, 0) { wrong.push(("DELETE TOP (1)", false, 120, taken as i64, 0)); }
        assert!(wrong.is_empty(), "(comando, com ROLLBACK, confirmados, total, sem achar a linha): {wrong:#?}");
    }

    /// O UPDATE espera a outra transação e decide pelo valor que ficou: nem o desfeito, nem o antigo.
    #[test]
    fn update_espera_e_reavalia_linha_disputada() {
        // (o que a outra sessão deixa aberto, como termina, comando que espera, linhas alteradas, SUM(v) no fim)
        let cases = [
            ("UPDATE t SET v = 5 WHERE id = 1", "ROLLBACK", "UPDATE t SET v = v + 10 WHERE v = 1", 1, 13),
            ("UPDATE t SET v = 5 WHERE id = 1", "COMMIT", "UPDATE t SET v = v + 10 WHERE v = 1", 0, 7),
            ("UPDATE t SET v = 5 WHERE id = 1", "ROLLBACK", "UPDATE t SET v = v + 10 WHERE v = 5", 0, 3),
            ("UPDATE t SET v = 5 WHERE id = 1", "COMMIT", "UPDATE t SET v = v + 10 WHERE v = 5", 1, 17),
            ("DELETE t WHERE id = 1", "ROLLBACK", "UPDATE t SET v = v + 10 WHERE id = 1", 1, 13),
            ("DELETE t WHERE id = 1", "COMMIT", "UPDATE t SET v = v + 10 WHERE id = 1", 0, 2),
            ("TRUNCATE TABLE t", "ROLLBACK", "UPDATE t SET v = v + 10 WHERE id = 1", 1, 13),
            ("INSERT t VALUES (3, 1)", "COMMIT", "UPDATE t SET v = v + 10 WHERE v = 1", 2, 24),
            ("INSERT t VALUES (3, 1)", "ROLLBACK", "UPDATE t SET v = v + 10 WHERE v = 1", 1, 13),
            ("UPDATE t SET v = 5 WHERE id = 1", "ROLLBACK", "UPDATE t SET v = t.v + 10 FROM t JOIN k ON k.v = t.v", 1, 13),
            ("UPDATE t SET v = 5 WHERE id = 1", "COMMIT", "UPDATE t SET v = t.v + 10 FROM t JOIN k ON k.v = t.v", 0, 7),
            ("UPDATE t SET v = 1 WHERE id = 2", "COMMIT", "DELETE t FROM t JOIN k ON k.v = t.v", 2, 0),
            // A cascata também altera a imagem que ficou, e não a que leu antes de esperar.
            ("UPDATE c SET x = 7", "COMMIT", "DELETE p WHERE id = 1", 1, 3),
        ];
        let mut wrong = Vec::new();
        for (open, end, sql, rows, sum) in cases {
            let engine = Arc::new(Engine::open(temp_engine_dir("reavalia")).unwrap());
            let mut other = engine.new_session();
            let mut run = |sql: &str| { engine.execute_in_session_strict(&mut other, sql).unwrap(); };
            run("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT t VALUES (1, 1), (2, 2)");
            run("CREATE TABLE k(v int NOT NULL); INSERT k VALUES (1)");
            run("CREATE TABLE p(id int NOT NULL PRIMARY KEY); INSERT p VALUES (1)");
            run("CREATE TABLE c(pid int NULL REFERENCES p(id) ON DELETE SET NULL, x int NOT NULL); INSERT c VALUES (1, 0)");
            run("BEGIN TRANSACTION");
            run(open);
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || engine.execute_in_session_strict(&mut engine.new_session(), sql).map(|r| r.rows_affected))
            };
            std::thread::sleep(std::time::Duration::from_millis(300));
            let waited = !waiter.is_finished();
            run(end);
            let affected = waiter.join().unwrap().map_err(|error| error.to_string());
            let total = inteiro(&engine, "SELECT ISNULL(SUM(v), 0) FROM t");
            let child = inteiro(&engine, "SELECT SUM(x + ISNULL(pid, 100)) FROM c");
            let expected_child = if open.contains(" c ") { 107 } else { 1 };
            if !waited || affected != Ok(rows) || total != sum || child != expected_child {
                wrong.push((open, end, sql, waited, affected, total, child));
            }
        }
        assert!(wrong.is_empty(), "(aberta, fim, comando, esperou, linhas, soma, filha): {wrong:#?}");
    }

    /// As linhas do OUTPUT INTO seguem a transação do comando: invisíveis até o COMMIT, desfeitas no ROLLBACK e na
    /// recuperação de queda, e encontradas pelo índice da tabela de destino.
    #[test]
    fn output_into_respeita_transacao_log_e_indices() {
        fn copy(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().map(Result::unwrap) {
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() { copy(&entry.path(), &target); } else { std::fs::copy(entry.path(), target).unwrap(); }
            }
        }

        let dir = temp_engine_dir("output_into");
        let engine = Engine::open(dir.clone()).unwrap();
        let mut session = engine.new_session();
        let mut run = |sql: &str| engine.execute_in_session_strict(&mut session, sql).map(|r| r.rows_affected).map_err(|e| e.to_string());
        run("CREATE TABLE t(id int NOT NULL, v int NOT NULL); INSERT t VALUES (1, 1), (2, 2)").unwrap();
        run("CREATE TABLE destino(id int NOT NULL, v int NOT NULL)").unwrap();
        run("CREATE UNIQUE INDEX ix_destino ON destino(id)").unwrap();
        let count = || inteiro(&engine, "SELECT COUNT(*) FROM destino");
        let seek = |id: i32| inteiro(&engine, &format!("SELECT COUNT(*) FROM destino WHERE id = {id}"));

        let mut wrong = Vec::new();
        for (id, sql) in [
            (10, "INSERT t OUTPUT inserted.id, inserted.v INTO destino VALUES (10, 10)"),
            (1, "UPDATE t SET v = v + 1 OUTPUT inserted.id, deleted.v INTO destino WHERE id = 1"),
            (2, "DELETE t OUTPUT deleted.id, deleted.v INTO destino WHERE id = 2"),
            (11, "MERGE t USING (SELECT 11 AS id) s ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, 0) OUTPUT inserted.id, inserted.v INTO destino;"),
        ] {
            let before = count();
            run("BEGIN TRANSACTION").unwrap();
            run(sql).unwrap();
            let open = count() - before;
            // Cópia dos arquivos com a transação aberta: o estado que uma queda deixaria.
            let crashed = temp_engine_dir("output_into_queda");
            copy(&dir, &crashed);
            let recovered = inteiro(&Engine::open(crashed).unwrap(), "SELECT COUNT(*) FROM destino") - before;
            run("ROLLBACK").unwrap();
            let undone = count() - before;
            run(sql).unwrap();
            let found = (count() - before, seek(id));
            if (open, recovered, undone, found) != (0, 0, 0, (1, 1)) { wrong.push((sql, open, recovered, undone, found)); }
        }
        assert!(wrong.is_empty(), "(comando, vistas antes do COMMIT, após queda, após ROLLBACK, (gravadas, pelo índice)): {wrong:#?}");

        // Índice único do destino: o comando inteiro é desfeito. E com #temp de origem, fora de transação, também grava.
        run("CREATE TABLE #o(id int NOT NULL)").unwrap();
        assert!(run("INSERT t OUTPUT inserted.id, inserted.v INTO destino VALUES (20, 0), (10, 0)").unwrap_err().contains("ix_destino"));
        assert_eq!((inteiro(&engine, "SELECT COUNT(*) FROM t WHERE id = 20"), seek(20)), (0, 0));
        run("INSERT #o OUTPUT inserted.id, 0 INTO destino VALUES (30)").unwrap();
        assert_eq!(seek(30), 1);

        // Colunas fora da lista recebem IDENTITY e DEFAULT, como num INSERT.
        run("CREATE TABLE registro(n int IDENTITY(1,1) PRIMARY KEY, id int NOT NULL, x int NOT NULL DEFAULT 7)").unwrap();
        assert_eq!(run("INSERT t OUTPUT inserted.id INTO registro(id) VALUES (40, 0), (41, 0)"), Ok(2));
        assert_eq!(inteiro(&engine, "SELECT SUM(n * 100 + x) FROM registro"), 314);
    }

    fn numero<T>(result: CasResult<T>) -> Result<T, i32> {
        result.map_err(|error| classify_error(&error).0)
    }

    /// PRIMARY KEY, UNIQUE e FOREIGN KEY esperam a transação que disputa a chave e decidem pelo que ficou confirmado.
    #[test]
    fn chaves_e_fk_esperam_a_transacao_que_disputa() {
        const MERGE_C: &str = "MERGE c USING (SELECT 11 AS id) s ON c.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, 1);";
        // (o que a outra sessão deixa aberto, como termina, comando que espera, linhas ou erro)
        let cases = [
            ("INSERT p(id) VALUES (5)", "COMMIT", "INSERT p(id) VALUES (5)", Err(2627)),
            ("INSERT p(id) VALUES (5)", "ROLLBACK", "INSERT p(id) VALUES (5)", Ok(1)),
            ("DELETE p WHERE id = 1", "COMMIT", "INSERT p(id) VALUES (1)", Ok(1)),
            ("DELETE p WHERE id = 1", "ROLLBACK", "INSERT p(id) VALUES (1)", Err(2627)),
            ("UPDATE p SET id = 7 WHERE id = 1", "COMMIT", "INSERT p(id) VALUES (7)", Err(2627)),
            ("UPDATE p SET id = 7 WHERE id = 1", "ROLLBACK", "INSERT p(id) VALUES (7)", Ok(1)),
            ("UPDATE p SET id = 7 WHERE id = 1", "COMMIT", "INSERT p(id) VALUES (1)", Ok(1)),
            ("UPDATE p SET id = 7 WHERE id = 1", "ROLLBACK", "INSERT p(id) VALUES (1)", Err(2627)),
            ("INSERT p(id) VALUES (5)", "ROLLBACK", "UPDATE p SET id = 5 WHERE id = 1", Ok(1)),
            ("INSERT p(id) VALUES (5)", "COMMIT", "UPDATE p SET id = 5 WHERE id = 1", Err(2627)),
            // Índice único, sem restrição na tabela.
            ("INSERT x VALUES ('a')", "COMMIT", "INSERT x VALUES ('a')", Err(2601)),
            ("INSERT x VALUES ('a')", "ROLLBACK", "INSERT x VALUES ('a')", Ok(1)),
            ("DELETE x WHERE s = 'z'", "ROLLBACK", "INSERT x VALUES ('z')", Err(2601)),
            // FK, nas duas ordens.
            ("DELETE p WHERE id = 1", "COMMIT", "INSERT c VALUES (11, 1)", Err(547)),
            ("DELETE p WHERE id = 1", "ROLLBACK", "INSERT c VALUES (11, 1)", Ok(1)),
            ("INSERT c VALUES (11, 1)", "COMMIT", "DELETE p WHERE id = 1", Err(547)),
            ("INSERT c VALUES (11, 1)", "ROLLBACK", "DELETE p WHERE id = 1", Ok(1)),
            ("INSERT p(id) VALUES (5)", "COMMIT", "INSERT c VALUES (11, 5)", Ok(1)),
            ("INSERT p(id) VALUES (5)", "ROLLBACK", "INSERT c VALUES (11, 5)", Err(547)),
            ("UPDATE c SET pid = 1 WHERE id = 10", "COMMIT", "UPDATE p SET id = 9 WHERE id = 1", Err(547)),
            // A filha excluída ou desviada pode voltar.
            ("DELETE c WHERE id = 10", "ROLLBACK", "DELETE p WHERE id = 2", Err(547)),
            ("DELETE c WHERE id = 10", "COMMIT", "DELETE p WHERE id = 2", Ok(1)),
            ("TRUNCATE TABLE c", "ROLLBACK", "DELETE p WHERE id = 2", Err(547)),
            ("UPDATE c SET pid = 1 WHERE id = 10", "ROLLBACK", "DELETE p WHERE id = 2", Err(547)),
            // MERGE, OUTPUT INTO e cascata.
            (MERGE_C, "COMMIT", "DELETE p WHERE id = 1", Err(547)),
            (MERGE_C, "ROLLBACK", "DELETE p WHERE id = 1", Ok(1)),
            ("DELETE p WHERE id = 1", "COMMIT", MERGE_C, Err(547)),
            ("INSERT x OUTPUT 5, 0 INTO p VALUES ('o')", "ROLLBACK", "INSERT p(id) VALUES (5)", Ok(1)),
            ("INSERT x OUTPUT 5, 0 INTO p VALUES ('o')", "COMMIT", "INSERT p(id) VALUES (5)", Err(2627)),
            ("DELETE p WHERE id = 1", "COMMIT", "INSERT x OUTPUT 11, 1 INTO c VALUES ('o')", Err(547)),
            ("INSERT d VALUES (2, 1)", "COMMIT", "DELETE g WHERE id = 1", Ok(1)),
            ("DELETE g WHERE id = 1", "ROLLBACK", "INSERT d VALUES (1, 1)", Err(2627)),
        ];
        let mut wrong = Vec::new();
        for (open, end, sql, expected) in cases {
            let engine = Arc::new(Engine::open(temp_engine_dir("chaves")).unwrap());
            let mut other = engine.new_session();
            let mut run = |sql: &str| { engine.execute_in_session_strict(&mut other, sql).unwrap(); };
            run("CREATE TABLE p(id int NOT NULL PRIMARY KEY, n int NOT NULL DEFAULT 0); INSERT p(id) VALUES (1), (2)");
            run("CREATE TABLE c(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES p(id)); INSERT c VALUES (10, 2)");
            run("CREATE TABLE x(s varchar(10) NOT NULL); INSERT x VALUES ('z')");
            run("CREATE UNIQUE INDEX ix_x ON x(s)");
            run("CREATE TABLE g(id int NOT NULL PRIMARY KEY); INSERT g VALUES (1)");
            run("CREATE TABLE d(id int NOT NULL PRIMARY KEY, gid int NOT NULL REFERENCES g(id) ON DELETE CASCADE); INSERT d VALUES (1, 1)");
            run("BEGIN TRANSACTION");
            run(open);
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || numero(engine.execute_in_session_strict(&mut engine.new_session(), sql)).map(|r| r.rows_affected))
            };
            std::thread::sleep(std::time::Duration::from_millis(250));
            let waited = !waiter.is_finished();
            run(end);
            let got = waiter.join().unwrap();
            let orphans = inteiro(&engine, "SELECT COUNT(*) FROM c WHERE pid IS NOT NULL AND NOT EXISTS (SELECT 1 FROM p WHERE p.id = c.pid)")
                + inteiro(&engine, "SELECT COUNT(*) FROM d WHERE NOT EXISTS (SELECT 1 FROM g WHERE g.id = d.gid)");
            let repeated = ["p", "c", "d"].iter().map(|t| inteiro(&engine, &format!("SELECT COUNT(*) - COUNT(DISTINCT id) FROM {t}"))).sum::<i64>()
                + inteiro(&engine, "SELECT COUNT(*) - COUNT(DISTINCT s) FROM x");
            if !waited || got != expected || orphans != 0 || repeated != 0 {
                wrong.push(format!("{open} | {end} | {sql}: esperou {waited}, deu {got:?} em vez de {expected:?}, {orphans} órfãs, {repeated} repetidas"));
            }
        }
        assert!(wrong.is_empty(), "{} de {}:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
    }

    /// Cada nível da cascata aplica a própria ação, por DELETE, MERGE e UPDATE. A recusa em qualquer nível desfaz tudo.
    #[test]
    fn cascata_alcanca_todos_os_niveis() {
        const A: &str = "CREATE TABLE a(id int NOT NULL PRIMARY KEY); INSERT a VALUES (1), (2);";
        const B: &str = "CREATE TABLE b(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES a(id) ON DELETE CASCADE); INSERT b VALUES (10, 1), (11, 1), (20, 2);";
        const DEL: &str = "DELETE a WHERE id = 1";
        const MERGE: &str = "MERGE a USING (SELECT 1 AS id) s ON a.id = s.id WHEN MATCHED THEN DELETE;";
        // Só por ON UPDATE a neta sente a mudança: a coluna que ela referencia é a FK da filha.
        let by_key = |b: &str, c: &str| format!("{A} INSERT a VALUES (9); \
            CREATE TABLE b(id int NOT NULL PRIMARY KEY, pid int NULL DEFAULT 9 UNIQUE REFERENCES a(id) ON DELETE {b}); INSERT b VALUES (10, 1), (20, 2); \
            CREATE TABLE c(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES b(pid) ON UPDATE {c}); INSERT c VALUES (100, 1), (200, 2)");
        let level3 = |action: &str| format!("{A} {B} CREATE TABLE c(id int NOT NULL PRIMARY KEY, pid int NULL DEFAULT 20 REFERENCES b(id) ON DELETE {action}); \
            INSERT c VALUES (100, 10), (110, 11), (200, 20)");
        let level4 = |action: &str| format!("{}; CREATE TABLE d(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES c(id) ON DELETE {action}); \
            INSERT d VALUES (1000, 100), (2000, 200)", level3("CASCADE"));
        let own = |action: &str, rows: &str| format!("CREATE TABLE a(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES a(id) {action}); \
            INSERT a VALUES (1, NULL), (2, NULL), (3, NULL), (5, NULL); {rows}");
        let chain = (10..60).map(|id| format!("INSERT a VALUES ({id}, {});", if id == 10 { 1 } else { id - 1 })).collect::<String>();
        let diamond = |b: &str, c1: &str, c2: &str| format!("{A} {B} \
            CREATE TABLE c(id int NOT NULL PRIMARY KEY, pid int NULL REFERENCES a(id) ON DELETE {b}); INSERT c VALUES (30, 1), (40, 2); \
            CREATE TABLE d(id int NOT NULL PRIMARY KEY, bid int NULL REFERENCES b(id) ON DELETE {c1}, cid int NULL REFERENCES c(id) ON DELETE {c2}); \
            INSERT d VALUES (1, 10, 30), (2, 20, 40)");
        let cycle = format!("CREATE TABLE a(id int NOT NULL PRIMARY KEY, pid int NULL); INSERT a VALUES (1, 10), (2, NULL); \
            {B} ALTER TABLE a ADD CONSTRAINT fk_ciclo FOREIGN KEY (pid) REFERENCES b(id) ON DELETE CASCADE");

        // (preparo, comando, erro, linhas no fim; None: nada muda)
        let cases: Vec<(String, &str, Option<i32>, Option<&str>)> = vec![
            (level3("CASCADE"), DEL, None, Some("a 2|b 20,2|c 200,20")),
            (level3("NO ACTION"), DEL, Some(547), None),
            (level3("SET NULL"), DEL, None, Some("a 2|b 20,2|c 100,-|c 110,-|c 200,20")),
            (level3("SET DEFAULT"), DEL, None, Some("a 2|b 20,2|c 100,20|c 110,20|c 200,20")),
            (level4("CASCADE"), DEL, None, Some("a 2|b 20,2|c 200,20|d 2000,200")),
            (level4("NO ACTION"), DEL, Some(547), None),
            (level4("SET NULL"), DEL, None, Some("a 2|b 20,2|c 200,20|d 1000,-|d 2000,200")),
            (by_key("SET NULL", "CASCADE"), DEL, None, Some("a 2|a 9|b 10,-|b 20,2|c 100,-|c 200,2")),
            (by_key("SET NULL", "NO ACTION"), DEL, Some(547), None),
            (by_key("SET DEFAULT", "CASCADE"), DEL, None, Some("a 2|a 9|b 10,9|b 20,2|c 100,9|c 200,2")),
            (by_key("SET DEFAULT", "SET NULL"), DEL, None, Some("a 2|a 9|b 10,9|b 20,2|c 100,-|c 200,2")),
            (by_key("SET DEFAULT", "NO ACTION"), DEL, Some(547), None),
            // O valor padrão aponta para linha que não existe, ou para a própria linha excluída.
            (by_key("SET DEFAULT", "CASCADE").replace("DEFAULT 9", "DEFAULT 7"), DEL, Some(547), None),
            (by_key("SET DEFAULT", "CASCADE").replace("DEFAULT 9", "DEFAULT 1"), DEL, Some(547), None),
            // Autorreferência: cadeia mais longa que o limite de ON UPDATE, linha que aponta para si e ciclo de linhas.
            (own("ON DELETE CASCADE", &chain), DEL, None, Some("a 2,-|a 3,-|a 5,-")),
            (own("ON DELETE CASCADE", "UPDATE a SET pid = 1 WHERE id = 1"), DEL, None, Some("a 2,-|a 3,-|a 5,-")),
            (own("ON DELETE CASCADE", "UPDATE a SET pid = 4 - id WHERE id IN (1, 3)"), DEL, None, Some("a 2,-|a 5,-")),
            (own("ON DELETE SET NULL", "UPDATE a SET pid = 4 - id WHERE id IN (1, 3)"), DEL, None, Some("a 2,-|a 3,-|a 5,-")),
            (own("", "UPDATE a SET pid = 1 WHERE id = 1"), DEL, None, Some("a 2,-|a 3,-|a 5,-")),
            (own("", "UPDATE a SET pid = 1 WHERE id = 3"), DEL, Some(547), None),
            (own("", "UPDATE a SET pid = 1 WHERE id = 3"), "DELETE a WHERE id IN (1, 3)", None, Some("a 2,-|a 5,-")),
            (own("ON DELETE CASCADE", "UPDATE a SET pid = 1 WHERE id = 3"), "DELETE a", None, Some("")),
            (cycle, DEL, None, Some("a 2,-|b 20,2")),
            // Losango: a linha sai por um caminho, e o outro só confere o que restou.
            (diamond("CASCADE", "CASCADE", "NO ACTION"), DEL, None, Some("a 2|b 20,2|c 40,2|d 2,20,40")),
            (diamond("CASCADE", "NO ACTION", "CASCADE"), DEL, None, Some("a 2|b 20,2|c 40,2|d 2,20,40")),
            (diamond("CASCADE", "SET NULL", "SET NULL"), DEL, None, Some("a 2|b 20,2|c 40,2|d 1,-,-|d 2,20,40")),
            (diamond("SET NULL", "CASCADE", "NO ACTION"), DEL, None, Some("a 2|b 20,2|c 30,-|c 40,2|d 2,20,40")),
            (diamond("NO ACTION", "CASCADE", "CASCADE"), DEL, Some(547), None),
            // ON UPDATE: vários níveis, recusa no último e linha do próprio comando alterada também pela cascata.
            (by_key("NO ACTION ON UPDATE CASCADE", "CASCADE"), "UPDATE a SET id = 5 WHERE id = 1", None, Some("a 2|a 5|a 9|b 10,5|b 20,2|c 100,5|c 200,2")),
            (by_key("NO ACTION ON UPDATE CASCADE", "NO ACTION"), "UPDATE a SET id = 5 WHERE id = 1", Some(547), None),
            (own("ON UPDATE CASCADE", "UPDATE a SET pid = 1 WHERE id = 3"), "UPDATE a SET id = id - 1", None, Some("a 0,-|a 1,-|a 2,0|a 4,-")),
            (own("", "UPDATE a SET pid = 2 WHERE id = 5"), "UPDATE a SET id = id - 1 WHERE id < 5", None, Some("a 0,-|a 1,-|a 2,-|a 5,2")),
        ];
        let state = |engine: &Engine| {
            let mut session = engine.new_session();
            let mut rows = Vec::new();
            for table in ["a", "b", "c", "d"] {
                let Ok(result) = engine.execute_in_session_strict(&mut session, &format!("SELECT * FROM {table} ORDER BY id")) else { continue };
                rows.extend(result.typed_rows.iter().map(|row| {
                    let values: Vec<_> = row.iter().map(|v| if v.is_null() { "-".into() } else { v.to_i64().unwrap().to_string() }).collect();
                    format!("{table} {}", values.join(","))
                }));
            }
            rows.join("|")
        };
        let mut wrong = Vec::new();
        for (setup, sql, error, expected) in &cases {
            for (sql, raft) in [Some((*sql, false)), Some((*sql, true)), (*sql == DEL).then_some((MERGE, false))].into_iter().flatten() {
                let engine = Engine::open(temp_engine_dir("cascata")).unwrap();
                let mut session = engine.new_session();
                numero(engine.execute_in_session_strict(&mut session, setup)).unwrap();
                let mut run = |sql: &str| {
                    let mut execute = || numero(engine.execute_in_session_strict(&mut session, sql)).map(|_| ());
                    if raft { cassql_core::det::scope(cassql_core::det::DetSeed::fresh(), execute) } else { execute() }
                };
                let before = state(&engine);
                run("BEGIN TRANSACTION").unwrap();
                let open = (run(sql).err(), run("ROLLBACK"));
                let undone = state(&engine);
                let got = (run(sql).err(), state(&engine));
                // O índice acompanha as linhas: a busca pela chave acha o mesmo que a varredura.
                let seek = |id: i32| inteiro(&engine, &format!("SELECT COUNT(*) FROM a WHERE id = {id}"));
                let indexed = (0..60).all(|id| seek(id) == got.1.split('|').filter(|row| *row == format!("a {id}") || row.starts_with(&format!("a {id},"))).count() as i64);
                let want = (*error, expected.map_or(before.clone(), String::from));
                if open != (*error, Ok(())) || undone != before || got != want || !indexed {
                    wrong.push(format!("{setup}\n  {sql} (Raft: {raft})\n  em transação {open:?}, após ROLLBACK {undone}\n  deu {got:?}\n  esperado {want:?}, índice {indexed}"));
                }
            }
        }

        // A neta em disputa é esperada, e quem decide é o que ficou.
        for (action, open, end, error, expected) in [
            ("CASCADE", "INSERT c VALUES (101, 10)", "COMMIT", None, "a 2|b 20,2|c 200,20"),
            ("NO ACTION", "INSERT c VALUES (101, 10)", "COMMIT", Some(547), "a 1|a 2|b 10,1|b 11,1|b 20,2|c 101,10|c 200,20"),
            ("NO ACTION", "INSERT c VALUES (101, 10)", "ROLLBACK", None, "a 2|b 20,2|c 200,20"),
            ("NO ACTION", "DELETE b WHERE id = 10", "ROLLBACK", None, "a 2|b 20,2|c 200,20"),
        ] {
            let engine = Arc::new(Engine::open(temp_engine_dir("cascata_disputa")).unwrap());
            let mut other = engine.new_session();
            let mut run = |sql: &str| { engine.execute_in_session_strict(&mut other, sql).unwrap(); };
            run(&level3(action));
            run("DELETE c WHERE id < 200");
            run("BEGIN TRANSACTION");
            run(open);
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || numero(engine.execute_in_session_strict(&mut engine.new_session(), DEL)).err())
            };
            std::thread::sleep(std::time::Duration::from_millis(250));
            let waited = !waiter.is_finished();
            run(end);
            let got = (waiter.join().unwrap(), state(&engine));
            if !waited || got != (error, expected.to_string()) {
                wrong.push(format!("{action} | {open} | {end}: esperou {waited}, deu {got:?}, esperado {:?}", (error, expected)));
            }
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// Duas inserções cruzadas: uma é a vítima (1205), cuja transação acaba ali, e a outra segue. O prazo longo não adia a escolha.
    #[test]
    fn insercoes_cruzadas_dao_deadlock() {
        for set in ["SET LOCK_TIMEOUT -1", "SET LOCK_TIMEOUT 60000"] {
            let engine = Arc::new(Engine::open(temp_engine_dir("chaves_deadlock")).unwrap());
            engine.execute_in_session_strict(&mut engine.new_session(), "CREATE TABLE t(id int NOT NULL PRIMARY KEY, dono int NOT NULL)").unwrap();
            let both = std::sync::Barrier::new(2);
            let started = Instant::now();
            let mut results = em_paralelo(&engine, 2, move |engine, session, i| {
                engine.execute_in_session_strict(session, &format!("{set}; BEGIN TRANSACTION; INSERT t VALUES ({i}, {i})")).unwrap();
                both.wait();
                let result = numero(engine.execute_in_session_strict(session, &format!("INSERT t VALUES ({}, {i})", 1 - i)).map(|r| r.rows_affected));
                let end = numero(engine.execute_in_session_strict(session, if result.is_ok() { "COMMIT" } else { "ROLLBACK" }).map(|_| ()));
                (result, end)
            });
            results.sort();
            // O ROLLBACK da vítima já não tem o que desfazer (3903).
            assert_eq!(results, [(Ok(1), Ok(())), (Err(1205), Err(3903))], "{set}");
            assert!(started.elapsed().as_secs() < 5, "{set}");
            assert_eq!(inteiro(&engine, "SELECT COUNT(*) * 10 + COUNT(DISTINCT dono) FROM t"), 21);
        }
    }

    /// A espera por linha, chave, tabela e objeto dura o que a sessão pediu com SET LOCK_TIMEOUT.
    #[test]
    fn espera_por_trava_segue_o_lock_timeout_da_sessao() {
        let engine = Arc::new(Engine::open(temp_engine_dir("lock_timeout")).unwrap());
        let mut owner = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut owner, sql).unwrap(); };
        const ROW: &str = "UPDATE t SET v = v + 10";
        const KEY: &str = "INSERT t VALUES (5, 0)";
        const OBJECT: &str = "CREATE TABLE novo(v int)";
        const TABLE: &str = "TRUNCATE TABLE u";
        const SCAN: &str = "BEGIN TRANSACTION; SELECT COUNT(*) FROM u";
        const SEEK: &str = "BEGIN TRANSACTION; SELECT v FROM u WHERE id = 1";
        run("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT t VALUES (1, 0)");
        run("CREATE TABLE u(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT u VALUES (1, 0)");
        run("CREATE PROCEDURE dbo.curto AS SET LOCK_TIMEOUT 0");
        run("CREATE PROCEDURE dbo.dentro AS BEGIN SET LOCK_TIMEOUT 1500; UPDATE t SET v = v + 10 END");
        run("BEGIN TRANSACTION; UPDATE t SET v = v + 1; INSERT t VALUES (5, 0); TRUNCATE TABLE u; CREATE TABLE novo(v int)");

        // (preparo, comando que espera, @@LOCK_TIMEOUT, duração mínima e máxima em ms)
        let mut cases = vec![
            // O SET de dentro da procedure vale nela e acaba com ela.
            ("SET LOCK_TIMEOUT 1500; EXEC dbo.curto", ROW, "1500", 1500, 4500),
            ("SET LOCK_TIMEOUT 0", "EXEC dbo.dentro", "0", 1500, 4500),
            // A subconsulta que esgota o prazo não espera outra vez.
            ("SET LOCK_TIMEOUT 1500", "BEGIN TRANSACTION; SELECT (SELECT COUNT(*) FROM u)", "1500", 1500, 2900),
        ];
        for sql in [ROW, KEY, OBJECT, TABLE, SCAN, SEEK] {
            cases.push(("SET LOCK_TIMEOUT 0", sql, "0", 0, 1400));
            cases.push(("SET LOCK_TIMEOUT 1500", sql, "1500", 1500, 4500));
            cases.push(("SET LOCK_TIMEOUT 8000", sql, "8000", 8000, u128::MAX));
        }
        let n = cases.len();
        let wrong: Vec<_> = em_paralelo(&engine, n, move |engine, session, i| {
            let (set, sql, shown, least, most) = cases[i];
            let shows = |session: &mut SessionState| {
                let value = engine.execute_in_session_strict(session, "SELECT @@LOCK_TIMEOUT").unwrap().rows;
                let option = engine.execute_in_session_strict(session, "DBCC USEROPTIONS").unwrap().rows;
                value == [[shown]] && option.contains(&vec!["lock_timeout".to_string(), shown.to_string()])
            };
            engine.execute_in_session_strict(session, set).unwrap();
            let before = shows(session);
            let started = Instant::now();
            let result = numero(engine.execute_in_session_strict(session, sql)).map(|done| done.rows);
            let ms = started.elapsed().as_millis();
            let after = shows(session);
            engine.close_session(session);
            (result != Err(1222) || !(least..most).contains(&ms) || !before || !after)
                .then(|| format!("{set} | {sql}: {result:?} em {ms} ms, valor mostrado certo antes {before} e depois {after}"))
        }).into_iter().flatten().collect();
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));

        let sem_prazo: Vec<_> = ["", "SET LOCK_TIMEOUT 0; SET LOCK_TIMEOUT -1", "SET LOCK_TIMEOUT -5"]
            .into_iter().map(|set| {
                let mut session = engine.new_session();
                let spid = session.session_id;
                let engine = engine.clone();
                let espera = std::thread::spawn(move || {
                    engine.execute_in_session_strict(&mut session, set).unwrap();
                    let erro = numero(engine.execute_in_session_strict(&mut session, ROW));
                    engine.close_session(&mut session);
                    erro.err()
                });
                (spid, espera)
            }).collect();
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        let limite = Instant::now() + std::time::Duration::from_secs(5);
        while lm.active_locks().iter().filter(|l| l.status != cassql_txn::LockStatus::Grant).count() < sem_prazo.len()
            && Instant::now() < limite && sem_prazo.iter().all(|(_, espera)| !espera.is_finished())
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_secs(8));
        let ainda_esperavam = sem_prazo.iter().all(|(_, espera)| !espera.is_finished());
        let iniciou_kill = Instant::now();
        for (spid, _) in &sem_prazo {
            engine.diag.kill_session((*spid).into());
        }
        for (_, espera) in sem_prazo {
            assert_eq!(espera.join().unwrap(), Some(596));
        }
        assert!(ainda_esperavam && iniciou_kill.elapsed().as_secs() < 3);

        run("COMMIT");
        assert_eq!(inteiro(&engine, "SELECT SUM(v) FROM t"), 1);
    }

    /// Espera alguém entrar na fila de uma trava. Um tempo fixo não serve: com a máquina ocupada, o comando pode nem ter começado.
    /// Falso se ele acabar sem esperar.
    pub(crate) fn entrou_na_fila(engine: &Engine, finished: impl Fn() -> bool) -> bool {
        let limit = Instant::now() + std::time::Duration::from_secs(60);
        while !finished() && Instant::now() < limit {
            let locks = engine.txn.lock().unwrap().lock_manager().clone();
            if locks.active_locks().iter().any(|lock| lock.status != cassql_txn::LockStatus::Grant) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    /// A leitura dentro de transação espera a tabela, pela varredura e pelo índice: o cancelamento e o KILL a interrompem, e quem
    /// esperou um ALTER TABLE lê com a definição nova.
    #[test]
    fn leitura_em_transacao_que_espera_pode_ser_interrompida() {
        let engine = Arc::new(Engine::open(temp_engine_dir("leitura_interrompe")).unwrap());
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        engine.next_spid.store(31_500, Ordering::Relaxed);
        let mut other = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut other, sql).unwrap(); };
        run("CREATE TABLE u(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT u VALUES (1, 7)");
        type Stop<'a> = &'a mut dyn FnMut(&Engine, u16);
        let wait = |sql: &'static str, stop: Stop| {
            let mut session = engine.new_session();
            let spid = session.session_id;
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    engine.execute_in_session_strict(&mut session, "SET LOCK_TIMEOUT 60000; BEGIN TRANSACTION").unwrap();
                    let result = numero(engine.execute_in_session_strict(&mut session, sql)).map(|done| done.rows);
                    engine.close_session(&mut session);
                    result
                })
            };
            let waited = entrou_na_fila(&engine, || waiter.is_finished());
            let started = Instant::now();
            stop(&engine, spid);
            let result = waiter.join().unwrap();
            cassql_types::cancel::clear(spid);
            assert!(waited && started.elapsed().as_secs() < 3, "{sql}: esperou {waited}, {:?} até parar, {result:?}", started.elapsed());
            result
        };
        for sql in ["SELECT MAX(v) FROM u", "SELECT v FROM u WHERE id = 1"] {
            run("BEGIN TRANSACTION; ALTER TABLE u ALTER COLUMN v bigint NOT NULL");
            assert_eq!(wait(sql, &mut |_, spid| cassql_types::cancel::request(spid)), Err(3617), "{sql}");
            assert_eq!(wait(sql, &mut |engine, spid| engine.diag.kill_session(spid.into())), Err(596), "{sql}");
            assert_eq!(wait(sql, &mut |_, _| run("COMMIT")), Ok(vec![vec!["7".to_string()]]), "{sql}");
        }

        // Com o lado esquerdo do APPLY vazio, o direito só dá as colunas, e o erro dele também encerra o comando.
        run("CREATE TABLE vazia(x int); BEGIN TRANSACTION; ALTER TABLE u ALTER COLUMN v int NOT NULL");
        const APPLY: &str = "SELECT * FROM vazia CROSS APPLY (SELECT v FROM u) d";
        assert_eq!(wait(APPLY, &mut |_, spid| cassql_types::cancel::request(spid)), Err(3617));
        assert_eq!(wait(APPLY, &mut |engine, spid| engine.diag.kill_session(spid.into())), Err(596));
        run("COMMIT");

        // As colunas são as da definição nova.
        run("BEGIN TRANSACTION; ALTER TABLE u ADD n int NOT NULL DEFAULT 3");
        assert_eq!(wait("SELECT * FROM u", &mut |_, _| run("COMMIT")), Ok(vec![["1", "7", "3"].map(String::from).to_vec()]));
    }

    /// A função na igualdade do JOIN espera uma tabela: prazo, cancelamento, KILL e deadlock encerram o comando na primeira espera.
    /// Com o outro lado vazio não há par a comparar, e o erro engolido viraria um resultado.
    #[test]
    fn erro_da_espera_na_chave_do_join_encerra_o_comando() {
        let engine = Arc::new(Engine::open(temp_engine_dir("join_espera")).unwrap());
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        engine.next_spid.store(32_000, Ordering::Relaxed);
        let mut owner = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut owner, sql).unwrap(); };
        run("CREATE TABLE u(v int NOT NULL); INSERT u VALUES (0); CREATE TABLE p(id int NOT NULL PRIMARY KEY)");
        run("CREATE TABLE a(id int); INSERT a VALUES (1), (2); CREATE TABLE b(id int); INSERT b VALUES (1), (2); CREATE TABLE vazia(id int)");
        run("CREATE FUNCTION dbo.f(@x int) RETURNS int AS BEGIN RETURN @x + (SELECT MAX(v) FROM u) END");
        assert_eq!(inteiro(&engine, "SELECT COUNT(*) FROM a JOIN b ON dbo.f(a.id) = b.id"), 2);
        let mut wrong = Vec::new();
        for right in ["b", "vazia"] {
            for (stop, expected) in [("prazo", 1222), ("cancelamento", 3617), ("KILL", 596), ("deadlock", 1205)] {
                run("BEGIN TRANSACTION; ALTER TABLE u ALTER COLUMN v bigint NOT NULL");
                let mut session = engine.new_session();
                let spid = session.session_id;
                let waiter = {
                    let engine = engine.clone();
                    std::thread::spawn(move || {
                        let ms = if stop == "prazo" { 1500 } else { 60_000 };
                        engine.execute_in_session_strict(&mut session, &format!("SET LOCK_TIMEOUT {ms}; BEGIN TRANSACTION; INSERT p VALUES (1)")).unwrap();
                        let started = Instant::now();
                        let sql = format!("SELECT a.id, r.id FROM a LEFT JOIN {right} r ON dbo.f(a.id) = r.id");
                        let result = numero(engine.execute_in_session_strict(&mut session, &sql)).map(|done| done.rows);
                        let ms = started.elapsed().as_millis();
                        engine.close_session(&mut session);
                        (result, ms)
                    })
                };
                let waited = entrou_na_fila(&engine, || waiter.is_finished());
                match stop {
                    "cancelamento" => cassql_types::cancel::request(spid),
                    "KILL" => engine.diag.kill_session(spid.into()),
                    // A chave é de quem espera: fecha o ciclo, e a vítima é ele, que mudou menos.
                    "deadlock" => run("INSERT p VALUES (1)"),
                    _ => {}
                }
                let (result, ms) = waiter.join().unwrap();
                cassql_types::cancel::clear(spid);
                run("ROLLBACK");
                if !waited || result != Err(expected) || (stop == "prazo" && ms >= 2900) {
                    wrong.push(format!("{stop}, direita {right}: esperou {waited}, deu {result:?} em {ms} ms, esperado {expected}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// A definição que o comando leu deixou de existir enquanto ele esperava: o ALTER TABLE foi desfeito, ou veio outro na mesma
    /// transação. O SELECT recomeça se ainda não causou nada; o resto devolve 1222, sem repetir o que já fez: número de sequência,
    /// soma em variável, função, procedure e linhas já entregues. O COMMIT simples do ALTER TABLE não entra aqui: quem esperou já tinha
    /// lido a definição nova, e segue sem recomeçar. FETCH e OPEN estão em tests/cursor_espera.rs.
    #[test]
    fn comando_que_esperou_alter_table_nao_repete_efeito() {
        let engine = Arc::new(Engine::open(temp_engine_dir("sem_repetir")).unwrap());
        let mut owner = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut owner, sql).unwrap(); };
        run("CREATE TABLE u(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT u VALUES (1, 7); CREATE TABLE um(x int); INSERT um VALUES (1), (2), (3)");
        run("CREATE TABLE feito(x int)");
        run("CREATE FUNCTION dbo.f1() RETURNS int AS BEGIN RETURN 1 END");
        run("CREATE FUNCTION dbo.maior() RETURNS int AS BEGIN RETURN (SELECT MAX(v) FROM u) END");
        run("CREATE TABLE calculada(id int, c AS dbo.maior()); INSERT calculada(id) VALUES (1)");
        run("CREATE PROCEDURE dbo.recebe @x int AS INSERT feito VALUES (@x)");
        run("CREATE PROCEDURE dbo.le AS BEGIN INSERT feito VALUES (0); SELECT v FROM u END");
        run("CREATE PROCEDURE dbo.guarda AS BEGIN INSERT feito VALUES (0); DECLARE @v int; SET @v = (SELECT MAX(v) FROM u); SELECT @v END");
        const CATCH: &str = "END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH";
        let mut wrong = Vec::new();
        // (comando, tudo o que o cliente recebe). `{C}` fecha o TRY e mostra o número do erro.
        for (sql, expected) in [
            ("SELECT 5; SELECT MAX(v) FROM u", "5|7"),
            ("DECLARE @a int = 0; SELECT @a = @a + v FROM u; SELECT @a", "7"),
            ("DECLARE @a int = 0, @n int; BEGIN TRY SELECT @a = @a + 1, @n = (SELECT MAX(v) FROM u) FROM um {C}; SELECT @a", "1222|1"),
            ("BEGIN TRY SELECT NEXT VALUE FOR dbo.sq, (SELECT MAX(v) FROM u) {C}; SELECT NEXT VALUE FOR dbo.sq", "1222|2"),
            ("BEGIN TRY SELECT dbo.f1(), (SELECT MAX(v) FROM u) {C}", "1222"),
            ("BEGIN TRY EXEC dbo.recebe @x = (SELECT MAX(v) FROM u) {C}; SELECT COUNT(*) FROM feito", "1222|0"),
            ("EXEC dbo.le; SELECT COUNT(*) FROM feito", "7|1"),
            ("BEGIN TRY EXEC dbo.guarda {C}; SELECT COUNT(*) FROM feito", "1222|1"),
            ("DECLARE @t TABLE(v int); INSERT @t EXEC dbo.le; SELECT v FROM @t; SELECT COUNT(*) FROM feito", "7|1"),
            // A variável recomeça com o comando: contar a primeira linha duas vezes gravaria 2, 3 e 4.
            ("DECLARE @n int = 0; UPDATE um SET @n = @n + 1, x = @n + 0 * (SELECT MAX(v) FROM u); SELECT @n, MIN(x), MAX(x) FROM um", "3,1,3"),
            ("DECLARE @n int = 0; MERGE um AS d USING (SELECT 1 AS k) AS s ON d.x > 0 WHEN MATCHED THEN UPDATE SET @n = @n + 1, x = @n + 0 * (SELECT MAX(v) FROM u); SELECT @n, MIN(x), MAX(x) FROM um", "3,1,3"),
            // Uma tabela só, com as colunas e as linhas da definição que ficou.
            ("SELECT * INTO novo FROM u; SELECT * FROM novo; SELECT COUNT(*) FROM sys.tables WHERE name = 'novo'", "1,7|1"),
            // O erro da função não vira valor da coluna calculada.
            ("BEGIN TRY SELECT c FROM calculada {C}", "1222"),
        ] {
            let sql = sql.replace("{C}", CATCH);
            for (begin, end) in [("", "ROLLBACK"), ("", "ALTER TABLE u DROP COLUMN n; COMMIT"), ("BEGIN TRANSACTION; ", "ROLLBACK"),
                ("BEGIN TRANSACTION; ", "ALTER TABLE u DROP COLUMN n; COMMIT")]
            {
                run("DROP SEQUENCE IF EXISTS dbo.sq; CREATE SEQUENCE dbo.sq START WITH 1; TRUNCATE TABLE feito");
                run("BEGIN TRANSACTION; ALTER TABLE u ADD n int NOT NULL DEFAULT 3");
                let reader = {
                    let (engine, sql) = (engine.clone(), format!("SET LOCK_TIMEOUT 60000; {begin}{sql}"));
                    std::thread::spawn(move || {
                        let mut session = engine.new_session();
                        let got = engine.execute_in_session_strict(&mut session, &sql).map(|done| {
                            let row = |row: &Vec<SqlValue>| row.iter().map(SqlValue::to_string_repr).collect::<Vec<_>>().join(",");
                            done.result_sets.iter().flat_map(|set| &set.rows).map(row).collect::<Vec<_>>().join("|")
                        });
                        engine.close_session(&mut session);
                        got
                    })
                };
                let waited = entrou_na_fila(&engine, || reader.is_finished());
                run(end);
                let got = reader.join().unwrap();
                if !waited || got.as_deref().ok() != Some(expected) {
                    wrong.push(format!("{begin}{sql} | {end}: esperou {waited}, deu {got:?}, esperado {expected}"));
                }
                // A tabela do INTO que ficou aberto saiu com a sessão.
                run(if begin.is_empty() { "DROP TABLE IF EXISTS novo" } else { "CREATE TABLE novo(x int); DROP TABLE novo" });
            }
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn sequencia_nao_pula_quando_o_insert_recomeca() {
        for (comando, pai, valores) in [
            ("INSERT t VALUES(NEXT VALUE FOR sq, 1)", false, "1"),
            ("INSERT t SELECT NEXT VALUE FOR sq, 1 FROM GENERATE_SERIES(1,3)", false, "1;2;3"),
            ("INSERT t(pai) VALUES(1)", false, "1"),
            ("INSERT t(pai) VALUES(1)", true, "1"),
        ] {
            for restart in [false, true] {
                let e = Arc::new(Engine::open(temp_engine_dir("sequencia_espera")).unwrap());
                let mut dona = e.new_session();
                e.execute_in_session_strict(&mut dona, "CREATE TABLE p(id int PRIMARY KEY); INSERT p VALUES(1); \
                    CREATE SEQUENCE sq START WITH 1; CREATE TABLE t(id int DEFAULT(NEXT VALUE FOR sq), pai int REFERENCES p(id))").unwrap();
                let alvo = if pai { "p" } else { "t" };
                e.execute_in_session_strict(&mut dona, &format!("BEGIN TRAN; ALTER TABLE {alvo} ADD provisoria int")).unwrap();
                std::thread::scope(|scope| {
                    let espera = scope.spawn(|| {
                        let mut s = e.new_session();
                        let r = e.execute_in_session_strict(&mut s, comando);
                        e.close_session(&mut s);
                        r
                    });
                    let enfileirou = entrou_na_fila(&e, || espera.is_finished());
                    assert_eq!(inteiro(&e, "SELECT COUNT(*) FROM sys.sequences WHERE name='sq'"), 1);
                    if restart {
                        e.execute_in_session_strict(&mut e.new_session(), "ALTER SEQUENCE sq RESTART WITH 11").unwrap();
                    }
                    e.execute_in_session_strict(&mut dona, "ROLLBACK").unwrap();
                    assert!(enfileirou);
                    espera.join().unwrap().unwrap();
                });
                let inicio = if restart { 11 } else { 1 };
                let esperados: Vec<_> = valores.split(';').enumerate().map(|(i, _)| vec![(inicio + i).to_string()]).collect();
                let r = e.execute_in_session_strict(&mut dona, "SELECT id FROM t ORDER BY id").unwrap();
                assert_eq!(r.rows, esperados, "{comando}, pai={pai}, restart={restart}");
                assert_eq!(inteiro(&e, "SELECT NEXT VALUE FOR sq"), (inicio + esperados.len()) as i64);
                e.close_session(&mut dona);
            }
        }
    }

    /// A espera pela chave termina por tempo, por cancelamento e por KILL, e não alcança quem não disputa a chave.
    #[test]
    fn espera_por_chave_pode_ser_interrompida() {
        let engine = Arc::new(Engine::open(temp_engine_dir("chaves_interrompe")).unwrap());
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        engine.next_spid.store(30_000, Ordering::Relaxed);
        let mut other = engine.new_session();
        let mut run = |sql: &str| { engine.execute_in_session_strict(&mut other, sql).unwrap(); };
        run("CREATE TABLE p(id int NOT NULL PRIMARY KEY, n int NOT NULL); INSERT p VALUES (1, 0)");
        run("CREATE TABLE c(id int NOT NULL PRIMARY KEY, pid int NOT NULL REFERENCES p(id))");
        run("BEGIN TRANSACTION; INSERT p VALUES (5, 0); UPDATE p SET n = 1 WHERE id = 1");

        let wait = |timeout_ms: u32, stop: fn(&Engine, u16)| {
            let mut session = engine.new_session();
            let spid = session.session_id;
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    let sql = format!("SET LOCK_TIMEOUT {timeout_ms}; INSERT p VALUES (5, 0)");
                    numero(engine.execute_in_session_strict(&mut session, &sql)).map(|r| r.rows_affected)
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(250));
            stop(&engine, spid);
            let result = waiter.join().unwrap();
            cassql_types::cancel::clear(spid);
            result
        };
        assert_eq!(wait(500, |_, _| ()), Err(1222));
        assert_eq!(wait(60_000, |_, spid| cassql_types::cancel::request(spid)), Err(3617));
        assert_eq!(wait(60_000, |engine, spid| engine.diag.kill_session(spid as i32)), Err(596));

        // A outra sessão só mudou `n` do pai 1: a filha dele e as outras chaves entram sem esperar.
        let started = Instant::now();
        engine.execute_in_session_strict(&mut engine.new_session(), "INSERT p VALUES (6, 0); INSERT c VALUES (1, 1), (2, 6)").unwrap();
        assert!(started.elapsed().as_secs() < 3);
    }

    /// KILL e cancelamento interrompem a espera de `sp_getapplock` na hora, e prazo 0 não espera.
    #[test]
    fn applock_para_no_kill_e_no_cancelamento() {
        type Stop = fn(&Engine, u16);
        let engine = Arc::new(Engine::open(temp_engine_dir("applock_interrompe")).unwrap());
        // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
        engine.next_spid.store(30_500, Ordering::Relaxed);
        let mut owner = engine.new_session();
        engine.execute_in_session_strict(&mut owner, "EXEC sp_getapplock 'a', 'Exclusive'").unwrap();

        let wait = |stop: Stop| {
            let mut session = engine.new_session();
            let spid = session.session_id;
            let waiter = {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    let result = engine.execute_in_session_strict(&mut session, "EXEC sp_getapplock 'a', 'Exclusive', 'Session', 30000");
                    (numero(result).map(|_| ()), Instant::now())
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(150));
            let started = Instant::now();
            stop(&engine, spid);
            let (result, ended) = waiter.join().unwrap();
            cassql_types::cancel::clear(spid);
            (result, ended.saturating_duration_since(started).as_millis())
        };
        let stops: [(Stop, i32); 2] = [
            (|_, spid| cassql_types::cancel::request(spid), 3617),
            (|engine, spid| { engine.diag.kill_session(spid as i32); }, 596),
        ];
        for (stop, number) in stops {
            // A melhor de três: a máquina pode estar ocupada.
            let tries = [wait(stop), wait(stop), wait(stop)];
            assert!(tries.iter().all(|(result, _)| *result == Err(number)), "{tries:?}");
            assert!(tries.iter().any(|(_, ms)| *ms < 100), "{number}: {tries:?}");
        }

        let started = Instant::now();
        assert_eq!(inteiro(&engine, "DECLARE @r int; EXEC @r = sp_getapplock 'a', 'Exclusive', 'Session', 0; SELECT @r"), -1);
        assert!(started.elapsed().as_millis() < 100, "{:?}", started.elapsed());
    }

    /// Trava de sessão morre com a sessão: quem fecha, e quem já espera, não deixa nada para o próximo dono do spid.
    #[test]
    fn applock_de_sessao_acaba_com_a_sessao() {
        let engine = Arc::new(Engine::open(temp_engine_dir("applock_sessao")).unwrap());
        engine.next_spid.store(32_500, Ordering::Relaxed);
        let pega = |engine: &Engine, session: &mut SessionState, sql: &str| {
            engine.execute_in_session_strict(session, sql).unwrap().typed_rows[0][0].to_i64().unwrap()
        };
        let mut dono = engine.new_session();
        let spid = dono.session_id;
        engine.execute_in_session_strict(&mut dono, "EXEC sp_getapplock 'a', 'Exclusive', 'Session'").unwrap();
        engine.close_session(&mut dono);
        // O próximo dono deste spid não pode herdar a trava: outra sessão pega na hora.
        engine.next_spid.store(spid, Ordering::Relaxed);
        let mut herdeiro = engine.new_session();
        assert_eq!(herdeiro.session_id, spid, "o mesmo spid tinha de voltar");
        let mut outra = engine.new_session();
        assert_eq!(pega(&engine, &mut outra, "DECLARE @r int; EXEC @r = sp_getapplock 'a', 'Exclusive', 'Session', 0; SELECT @r"), 0);
        engine.close_session(&mut outra);
        engine.close_session(&mut herdeiro);

        engine.next_spid.store(spid, Ordering::Relaxed);
        let mut dono = engine.new_session();
        assert_eq!(dono.session_id, spid);
        engine.execute_in_session_strict(&mut dono, "EXEC sp_getapplock 'b', 'Exclusive', 'Session'").unwrap();
        let espera = {
            let engine = engine.clone();
            std::thread::spawn(move || {
                let mut s = engine.new_session();
                let spid = s.session_id;
                let codigo = engine.execute_in_session_strict(&mut s, "DECLARE @r int; EXEC @r = sp_getapplock 'b', 'Exclusive', 'Session', 30000; SELECT @r")
                    .unwrap().typed_rows[0][0].to_i64().unwrap();
                engine.close_session(&mut s);
                (spid, codigo)
            })
        };
        assert!(entrou_na_fila(&engine, || false));
        engine.close_session(&mut dono);
        let (spid_espera, codigo_espera) = espera.join().unwrap();
        assert_eq!(codigo_espera, 1);
        assert_ne!(spid_espera, spid);

        // A de transação sai no COMMIT e no ROLLBACK; a de sessão atravessa os lotes.
        let mut dono = engine.new_session();
        let mut outra = engine.new_session();
        engine.execute_in_session_strict(&mut dono, "BEGIN TRAN; EXEC sp_getapplock 'c', 'Exclusive', 'Transaction'; COMMIT").unwrap();
        assert_eq!(pega(&engine, &mut outra, "DECLARE @r int; EXEC @r = sp_getapplock 'c', 'Exclusive', 'Transaction', 0; SELECT @r"), 0);
        engine.execute_in_session_strict(&mut outra, "EXEC sp_releaseapplock 'c'").unwrap();
        engine.execute_in_session_strict(&mut dono, "BEGIN TRAN; EXEC sp_getapplock 'c', 'Exclusive', 'Transaction'; ROLLBACK").unwrap();
        assert_eq!(pega(&engine, &mut outra, "DECLARE @r int; EXEC @r = sp_getapplock 'c', 'Exclusive', 'Transaction', 0; SELECT @r"), 0);
        engine.execute_in_session_strict(&mut dono, "EXEC sp_getapplock 'd', 'Exclusive', 'Session'").unwrap();
        engine.execute_in_session_strict(&mut dono, "SELECT 1").unwrap();
        assert_eq!(pega(&engine, &mut outra, "DECLARE @r int; EXEC @r = sp_getapplock 'd', 'Exclusive', 'Session', 0; SELECT @r"), -1);
        assert_eq!(pega(&engine, &mut outra, "SET LOCK_TIMEOUT 0; DECLARE @r int; EXEC @r = sp_getapplock 'd', 'Exclusive', 'Session'; SELECT @r"), -1);
        engine.close_session(&mut outra);
        engine.close_session(&mut dono);
    }

    #[test]
    fn applock_de_sessao_sobrevive_ao_commit_e_rollback() {
        let engine = Engine::open(temp_engine_dir("applock_dono")).unwrap();
        let (mut dono, mut outra) = (engine.new_session(), engine.new_session());
        for fim in ["COMMIT", "ROLLBACK"] {
            engine.execute_in_session_strict(&mut dono, &format!("BEGIN TRAN; EXEC sp_getapplock @Resource='r', @LockMode='Exclusive', @LockOwner='Session'; {fim}")).unwrap();
            let check = "DECLARE @r int; EXEC @r=sp_getapplock 'r','Exclusive','Session',0; SELECT @r";
            assert_eq!(engine.execute_in_session_strict(&mut outra, check).unwrap().rows, [["-1"]]);
            let r = engine.execute_in_session_strict(&mut dono, "BEGIN TRAN; DECLARE @r int; EXEC @r=sp_releaseapplock 'r','Session'; ROLLBACK; SELECT @r").unwrap();
            assert_eq!(r.rows, [["0"]]);
            assert_eq!(engine.execute_in_session_strict(&mut outra, check).unwrap().rows, [["0"]]);
            engine.execute_in_session_strict(&mut outra, "EXEC sp_releaseapplock 'r','Session'").unwrap();
        }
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

    fn copiar_pasta(de: &std::path::Path, para: &std::path::Path) {
        std::fs::create_dir_all(para).unwrap();
        for item in std::fs::read_dir(de).unwrap().map(Result::unwrap).filter(|i| i.file_type().unwrap().is_file()) {
            std::fs::copy(item.path(), para.join(item.file_name())).unwrap();
        }
    }

    const LINHAS_MOVIDAS: &str = "SELECT COUNT(*), COUNT(DISTINCT id), SUM(id), SUM(v), SUM(LEN(p)) FROM t";

    /// Queda com 30 linhas excluídas por uma transação aberta e o espaço delas ocupado por outra, já confirmada: a recuperação
    /// põe todas em páginas novas. Devolve a pasta e o que ela deve ter.
    fn queda_com_linhas_sem_lugar(tag: &str) -> (PathBuf, Vec<Vec<String>>) {
        let vivo = temp_engine_dir(tag);
        let engine = Engine::open(vivo.clone()).unwrap();
        let (mut a, mut b) = (engine.new_session(), engine.new_session());
        let run = |sessao: &mut SessionState, sql: &str| { engine.execute_in_session_strict(sessao, sql).unwrap(); };
        let linhas: Vec<_> = (1..=90).map(|id| format!("({id}, {id}, REPLICATE('a', 2500))")).collect();
        run(&mut a, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL, p varchar(8000) NULL)");
        run(&mut a, &format!("INSERT t VALUES {}", linhas.join(",")));
        run(&mut a, "BEGIN TRAN; DELETE t WHERE id % 3 = 1");
        run(&mut b, "UPDATE t SET p = REPLICATE('b', 4500) WHERE id % 3 = 2");
        let caida = temp_engine_dir(&format!("{tag}_caida"));
        copiar_pasta(&vivo, &caida);
        (caida, vec![vec!["90".into(), "90".into(), "4095".into(), "4095".into(), "285000".into()]])
    }

    /// Queda antes de cada página que a recuperação grava depois de mover a primeira linha, inclusive as expulsas do cache: nenhuma
    /// linha posta em lugar novo está no disco sem o registro dela no WAL, e a recuperação seguinte dá o mesmo resultado, com o WAL
    /// como está ou sem o registro que ainda não tinha passado pelo fsync.
    #[test]
    fn queda_antes_de_cada_pagina_gravada_na_recuperacao() {
        use cassql_storage::{Page, PAGE_SIZE};

        let (caida, esperado) = queda_com_linhas_sem_lugar("ordem_wal");
        let paginas_antes = std::fs::metadata(caida.join("casdata.db")).unwrap().len() / PAGE_SIZE as u64;
        let (dir, fotos) = (temp_engine_dir("ordem_wal_rec"), temp_engine_dir("ordem_wal_fotos"));
        copiar_pasta(&caida, &dir);
        let total = Arc::new(AtomicU64::new(0));
        {
            let catalog = Mutex::new(CatalogManager::open_with_buffer_pool(dir.clone(), 16).unwrap());
            let mut wal = WalManager::open(dir.join("caswal.log")).unwrap();
            let (de, para, n) = (dir.clone(), fotos.clone(), total.clone());
            catalog.lock().unwrap().storage().set_pre_write_hook(Arc::new(move || {
                copiar_pasta(&de, &para.join(n.fetch_add(1, Ordering::SeqCst).to_string()));
                Ok(())
            }), wal.failure_flag());
            Engine::recover_local_wal(&catalog, &mut wal).unwrap();
        }
        let confere = |foto: &std::path::Path, quando: &str| {
            let mut engine = Engine::open_with_buffer_pool(foto.to_path_buf(), 16).unwrap();
            assert_eq!(engine.execute(LINHAS_MOVIDAS).unwrap().rows, esperado, "{quando}");
        };
        let (mut no_disco, mut sem_registro) = (0, 0);
        for n in 0..total.load(Ordering::SeqCst) {
            let foto = fotos.join(n.to_string());
            let registros = WalManager::open(foto.join("caswal.log")).unwrap().read_all().unwrap();
            let movidas: Vec<(u64, u16)> = registros.iter().filter(|r| r.txn_id == RECOVERY_TXN)
                .filter_map(|r| match &r.rtype { WalRecordType::Insert { rid, .. } => *rid, _ => None }).collect();
            let dados = std::fs::read(foto.join("casdata.db")).unwrap();
            let gravadas: Vec<(u64, u16)> = (paginas_antes..(dados.len() / PAGE_SIZE) as u64).flat_map(|pid| {
                let inicio = pid as usize * PAGE_SIZE;
                Page::from_bytes(&dados[inicio..inicio + PAGE_SIZE], pid).iter_records_with_slots().into_iter().map(move |(slot, _)| (pid, slot))
            }).collect();
            assert!(gravadas.iter().all(|rid| movidas.contains(rid)), "foto {n}: linha no disco sem registro no WAL");
            no_disco += usize::from(!gravadas.is_empty());
            if movidas.last().is_some_and(|rid| !gravadas.contains(rid)) {
                sem_registro += 1;
                let cortada = temp_engine_dir("ordem_wal_corte");
                copiar_pasta(&foto, &cortada);
                let ultimo = 8 + serde_json::to_vec(registros.last().unwrap()).unwrap().len();
                let wal = std::fs::read(cortada.join("caswal.log")).unwrap();
                std::fs::write(cortada.join("caswal.log"), &wal[..wal.len() - ultimo]).unwrap();
                confere(&cortada, &format!("foto {n}, sem o último registro"));
                let _ = std::fs::remove_dir_all(cortada);
            }
            if !movidas.is_empty() { confere(&foto, &format!("foto {n}")); }
        }
        assert!(no_disco > 2 && sem_registro > 2, "o cenário não passou pelo intervalo: {no_disco}, {sem_registro}");
        for pasta in [caida, dir, fotos] { let _ = std::fs::remove_dir_all(pasta); }
    }

    /// O WAL deixa de aceitar gravação no meio da recuperação: a abertura falha, e a linha sem registro não vai ao disco.
    #[test]
    #[cfg(windows)]
    fn wal_sem_gravacao_na_recuperacao_nao_leva_linha_ao_disco() {
        let (caida, esperado) = queda_com_linhas_sem_lugar("wal_cheio");
        {
            let catalog = Mutex::new(CatalogManager::open_with_buffer_pool(caida.clone(), 16).unwrap());
            let path = caida.join("caswal.log");
            let mut wal = WalManager::open(path.clone()).unwrap();
            let trava: Mutex<Option<std::fs::File>> = Mutex::new(None);
            catalog.lock().unwrap().storage().set_pre_write_hook(Arc::new(move || {
                trava.lock().unwrap().get_or_insert_with(|| {
                    let arquivo = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                    arquivo.try_lock().unwrap();
                    arquivo
                });
                Ok(())
            }), wal.failure_flag());
            assert!(matches!(Engine::recover_local_wal(&catalog, &mut wal), Err(CasError::Io(_))));
        }
        let mut engine = Engine::open_with_buffer_pool(caida.clone(), 16).unwrap();
        assert_eq!(engine.execute(LINHAS_MOVIDAS).unwrap().rows, esperado);
        drop(engine);
        let _ = std::fs::remove_dir_all(caida);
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
        // WAL de versão anterior, sem o Checkpoint que hoje acompanha o Commit: ali o redo ainda acontece.
        let committed = {
            let old_wal = dir.join("anterior.log");
            std::fs::write(&old_wal, &pending).unwrap();
            let mut wal = WalManager::open(old_wal.clone()).unwrap();
            wal.append(records.last().unwrap().txn_id, WalRecordType::Commit).unwrap();
            wal.flush().unwrap();
            std::fs::read(&old_wal).unwrap()
        };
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
                    rid: None,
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
    fn variaveis_de_tabela_ficam_no_escopo_da_funcao() {
        let eng = Engine::open(temp_engine_dir("escopo_tabela_funcao")).unwrap();
        let mut s = eng.new_session();
        let mut run = |sql| eng.execute_in_session_strict(&mut s, sql).unwrap().rows;
        run("CREATE TYPE dbo.lista AS TABLE(id int)");
        run("CREATE FUNCTION dbo.rec(@a dbo.lista READONLY, @n int) RETURNS int AS BEGIN
            IF @n = 0 RETURN 0; RETURN (SELECT COUNT(*) FROM @a WHERE id <= @n) + dbo.rec(@a, @n - 1); END");
        run("CREATE FUNCTION dbo.aninhada(@b dbo.lista READONLY, @n int) RETURNS int AS BEGIN RETURN dbo.rec(@b, @n); END");
        run("CREATE FUNCTION dbo.falha(@b dbo.lista READONLY, @n int) RETURNS int AS BEGIN
            DECLARE @a TABLE(id int); INSERT @a VALUES (77); SET @n = 99; RETURN (SELECT COUNT(*) FROM @b) / 0; END");
        run("CREATE FUNCTION dbo.linha(@l dbo.lista READONLY, @n int) RETURNS TABLE AS RETURN
            (SELECT (SELECT COUNT(*) FROM @l WHERE id <= @n) AS n)");
        run("CREATE FUNCTION dbo.multi(@l dbo.lista READONLY, @n int) RETURNS @r TABLE(n int) AS BEGIN
            INSERT @r SELECT (SELECT COUNT(*) FROM @l WHERE id <= @n); RETURN; END");
        run("DECLARE @a dbo.lista, @b dbo.lista, @n int = 42; INSERT @a VALUES (1),(2),(3); INSERT @b VALUES (5),(6);
            DECLARE @r TABLE(n int); INSERT @r VALUES (99)");
        assert_eq!(run("SELECT id, dbo.aninhada(@a,id) FROM @a ORDER BY id"), [["1", "1"], ["2", "3"], ["3", "6"]]);
        assert_eq!(run("BEGIN TRY SELECT dbo.falha(@b,@n); END TRY BEGIN CATCH
            SELECT ERROR_NUMBER(), @n, (SELECT SUM(id) FROM @a), (SELECT SUM(id) FROM @b); END CATCH"), [["8134", "42", "6", "11"]]);
        assert_eq!(run("SELECT a.id, f.n, g.n FROM @a a CROSS APPLY dbo.linha(@a,a.id) f
            CROSS APPLY dbo.multi(@a,a.id) g ORDER BY a.id"), [["1", "1", "1"], ["2", "2", "2"], ["3", "3", "3"]]);
        assert_eq!(run("SELECT n FROM @r"), [["99"]]);
    }

    #[test]
    fn parametro_de_tabela_da_funcao_e_somente_leitura() {
        let eng = Engine::open(temp_engine_dir("tabela_funcao_readonly")).unwrap();
        let mut s = eng.new_session();
        eng.execute_in_session_strict(&mut s, "CREATE TYPE dbo.lista AS TABLE(id int);
            DECLARE @l dbo.lista; INSERT @l VALUES (1)").unwrap();
        for (index, dml) in ["INSERT @p VALUES (2)", "UPDATE a SET id = 2 FROM @p a", "DELETE FROM @p",
            "MERGE @p AS a USING (VALUES(1)) AS b(id) ON a.id=b.id WHEN MATCHED THEN DELETE;",
            "DECLARE @q TABLE(id int); INSERT @q OUTPUT inserted.id INTO @p VALUES (2)"].into_iter().enumerate() {
            let ddl = format!("CREATE FUNCTION dbo.f{index}(@p dbo.lista READONLY) RETURNS int AS BEGIN {dml}; RETURN 0; END");
            let err = eng.execute_in_session_strict(&mut s, &ddl).unwrap_err();
            assert!(matches!(err, CasError::Sql { number: 10700, .. }), "{dml}: {err:?}");
        }
        assert_eq!(eng.execute_in_session_strict(&mut s, "INSERT @l VALUES (3); SELECT id FROM @l ORDER BY id").unwrap().rows,
            [["1"], ["3"]]);
    }

    #[test]
    fn atribuicao_por_linha_calcula_a_subconsulta_uma_vez() {
        let mut eng = Engine::open(temp_engine_dir("atribuicao_subconsulta")).unwrap();
        eng.execute("CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES (1),(2),(3)").unwrap();
        let r = eng.execute("DECLARE @x int = 1; SELECT @x = @x + (SELECT COUNT(*) FROM t WHERE id <= @x) FROM t; SELECT @x").unwrap();
        assert_eq!(r.rows, [["4"]]);
        let r = eng.execute("DECLARE @y int = 0; UPDATE t SET @y = @y + (SELECT COUNT(*) FROM t WHERE id <= @y + 1); SELECT @y").unwrap();
        assert_eq!(r.rows, [["3"]]);
        for (ddl, t) in [("CREATE TABLE #t(id int)", "#t"), ("DECLARE @t TABLE(id int)", "@t")] {
            let r = eng.execute(&format!("{ddl}; INSERT {t} VALUES (1),(2),(3); DECLARE @y int = 0;
                UPDATE {t} SET @y = @y + (SELECT COUNT(*) FROM {t} WHERE id <= @y + 1); SELECT @y")).unwrap();
            assert_eq!(r.rows, [["3"]], "{t}");
        }
    }

    #[test]
    fn subconsulta_com_newid_da_um_valor_por_linha() {
        let mut eng = Engine::open(temp_engine_dir("subconsulta_newid")).unwrap();
        eng.execute("CREATE TABLE t(id int); INSERT t VALUES (1),(2),(3); CREATE TABLE g(g uniqueidentifier)").unwrap();
        for sub in ["(SELECT NEWID())", "(SELECT TOP 1 newid() FROM t)", "(SELECT (SELECT NEWID()))",
            "(SELECT CRYPT_GEN_RANDOM(16))"] {
            let r = eng.execute(&format!("SELECT COUNT(DISTINCT v) FROM (SELECT {sub} AS v FROM t) q")).unwrap();
            assert_eq!(r.rows, [["3"]], "{sub}");
        }
        let r = eng.execute("INSERT g SELECT (SELECT NEWID()) FROM t; SELECT COUNT(DISTINCT g) FROM g").unwrap();
        assert_eq!(r.rows, [["3"]]);
    }

    #[test]
    fn mesma_variavel_de_tabela_em_dois_parametros() {
        let eng = Engine::open(temp_engine_dir("tabela_em_dois_parametros")).unwrap();
        let mut s = eng.new_session();
        let mut run = |sql| eng.execute_in_session_strict(&mut s, sql).map(|r| r.rows).unwrap();
        run("CREATE TYPE dbo.lista AS TABLE(id int); DECLARE @l dbo.lista; INSERT @l VALUES (1),(2)");
        run("CREATE FUNCTION dbo.f(@a dbo.lista READONLY, @b dbo.lista READONLY) RETURNS int AS BEGIN
            RETURN (SELECT COUNT(*) FROM @a) * 10 + (SELECT COUNT(*) FROM @b); END");
        assert_eq!(run("SELECT dbo.f(@l, @l)"), [["22"]]);
        assert_eq!(run("SELECT COUNT(*) FROM @l"), [["2"]]);
    }

    #[test]
    fn funcao_nao_pode_redeclarar_um_parametro_de_tabela() {
        let eng = Engine::open(temp_engine_dir("parametro_de_tabela_redeclarado")).unwrap();
        let mut s = eng.new_session();
        let mut run = |sql| eng.execute_in_session_strict(&mut s, sql).map(|r| r.rows);
        run("CREATE TYPE dbo.lista AS TABLE(id int); DECLARE @l dbo.lista; INSERT @l VALUES (1)").unwrap();
        for (ddl, call) in [
            ("CREATE FUNCTION dbo.f(@p dbo.lista READONLY) RETURNS int AS BEGIN DECLARE @p dbo.lista; RETURN 0; END", "SELECT dbo.f(@l)"),
            ("CREATE FUNCTION dbo.g(@p dbo.lista READONLY) RETURNS @p TABLE(id int) AS BEGIN RETURN; END", "SELECT id FROM dbo.g(@l)"),
            ("CREATE FUNCTION dbo.h(@p dbo.lista READONLY, @p dbo.lista READONLY) RETURNS int AS BEGIN RETURN 0; END", "SELECT dbo.h(@l,@l)"),
        ] {
            let created = run(ddl);
            // parâmetro repetido ainda é recusado só na chamada
            assert_eq!(created.is_ok(), call.contains("dbo.h("), "{call}");
            let error = created.and_then(|_| run(call)).unwrap_err();
            assert!(matches!(error, CasError::Sql { number: 134, .. }), "{call}: {error:?}");
            assert_eq!(run("SELECT id FROM @l").unwrap(), [["1"]]);
        }
    }

    #[test]
    fn update_le_a_tabela_antes_de_gravar_a_primeira_linha() {
        let mut eng = Engine::open(temp_engine_dir("update_subconsulta_antes_gravacao")).unwrap();
        let result = eng.execute("CREATE TABLE t(id int PRIMARY KEY, n int); INSERT t VALUES (1,1),(2,2),(3,3);
            UPDATE t SET n = (SELECT SUM(i.n) FROM t i WHERE i.id <= t.id) + (SELECT SUM(n) FROM t);
            SELECT n FROM t ORDER BY id").unwrap();
        assert_eq!(result.rows, [["7"], ["9"], ["12"]]);
    }

    #[test]
    fn merge_le_a_tabela_antes_de_gravar_a_primeira_acao() {
        let mut eng = Engine::open(temp_engine_dir("merge_subconsulta_antes_gravacao")).unwrap();
        let result = eng.execute("CREATE TABLE t(id int PRIMARY KEY, n int); INSERT t VALUES (1,1),(2,2),(3,3);
            MERGE t AS a USING (VALUES (2),(4)) AS b(id) ON a.id = b.id
            WHEN MATCHED THEN DELETE
            WHEN NOT MATCHED BY TARGET THEN INSERT VALUES (b.id, (SELECT SUM(n) FROM t))
            WHEN NOT MATCHED BY SOURCE AND a.id = 3 THEN UPDATE SET n = (SELECT SUM(n) FROM t);
            SELECT id, n FROM t ORDER BY id").unwrap();
        assert_eq!(result.rows, [["1", "1"], ["3", "6"], ["4", "6"]]);
    }

    #[test]
    fn subconsultas_nao_consumem_valores_de_sequencia() {
        let eng = Engine::open(temp_engine_dir("sequencia_subconsulta")).unwrap();
        let mut s = eng.new_session();
        eng.execute_in_session_strict(&mut s, "CREATE SEQUENCE dbo.s START WITH 10").unwrap();
        for sql in ["SELECT (SELECT NEXT VALUE FOR dbo.s)",
            "SELECT * FROM (SELECT NEXT VALUE FOR dbo.s AS n) t",
            "WITH t AS (SELECT NEXT VALUE FOR dbo.s AS n) SELECT n FROM t"] {
            let error = eng.execute_in_session_strict(&mut s, sql).unwrap_err();
            assert!(matches!(error, CasError::Sql { number: 11719, .. }), "{sql}: {error:?}");
        }
        assert_eq!(eng.execute_in_session_strict(&mut s, "SELECT NEXT VALUE FOR dbo.s").unwrap().rows, [["10"]]);
    }

    #[test]
    fn subconsultas_em_gatilho_visao_e_cte_usam_o_escopo_correto() {
        let mut eng = Engine::open(temp_engine_dir("subconsulta_modulos")).unwrap();
        eng.execute("CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES (1),(2),(3); CREATE TABLE audit(n int)").unwrap();
        eng.execute("CREATE FUNCTION dbo.fn_ate(@id int) RETURNS int AS BEGIN
            RETURN (SELECT COUNT(*) FROM t WHERE id <= @id); END").unwrap();
        eng.execute("CREATE VIEW dbo.v AS SELECT id, dbo.fn_ate(id) AS n FROM t").unwrap();
        let r = eng.execute("WITH c AS (SELECT id, n FROM dbo.v) SELECT id, n, dbo.fn_ate(id) FROM c ORDER BY id").unwrap();
        assert_eq!(r.rows, [["1", "1", "1"], ["2", "2", "2"], ["3", "3", "3"]]);
        eng.execute("CREATE TRIGGER dbo.tr ON t AFTER DELETE AS BEGIN
            INSERT audit SELECT (SELECT COUNT(*) FROM deleted) * 10 + (SELECT COUNT(*) FROM t); END").unwrap();
        let r = eng.execute("DELETE FROM t WHERE id < (SELECT MAX(id) FROM t); SELECT n FROM audit").unwrap();
        assert_eq!(r.rows, [["21"]]);
    }

    #[test]
    fn subconsulta_rele_cte_correlacionada_no_apply() {
        let mut eng = Engine::open(temp_engine_dir("subconsulta_cte_apply")).unwrap();
        let r = eng.execute("CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES (1),(2),(3);
            SELECT o.id, a.n FROM t o CROSS APPLY
            (WITH c AS (SELECT o.id AS n) SELECT (SELECT n FROM c) AS n) a ORDER BY o.id").unwrap();
        assert_eq!(r.rows, [["1", "1"], ["2", "2"], ["3", "3"]]);
        let r = eng.execute("SELECT o.id, (WITH c AS (SELECT o.id AS n) SELECT (SELECT n FROM c)) FROM t o ORDER BY o.id").unwrap();
        assert_eq!(r.rows, [["1", "1"], ["2", "2"], ["3", "3"]]);
    }

    #[test]
    fn visao_com_funcao_nao_herda_cte_da_consulta() {
        let mut eng = Engine::open(temp_engine_dir("visao_escopo_cte")).unwrap();
        eng.execute("CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES (1),(2),(3)").unwrap();
        eng.execute("CREATE FUNCTION dbo.fn_ate(@id int) RETURNS int AS BEGIN
            RETURN (SELECT COUNT(*) FROM t WHERE id <= @id); END").unwrap();
        eng.execute("CREATE VIEW dbo.v AS SELECT id, dbo.fn_ate(id) AS n FROM t").unwrap();
        let r = eng.execute("WITH t AS (SELECT 99 AS id) SELECT v.id, v.n FROM dbo.v v CROSS JOIN t ORDER BY v.id").unwrap();
        assert_eq!(r.rows, [["1", "1"], ["2", "2"], ["3", "3"]]);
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
    fn sql_dinamico_nao_ve_variaveis_de_quem_chama() {
        let engine = Engine::open(temp_engine_dir("dinamico_escopo")).unwrap();
        let mut s = engine.new_session();
        let run = |s: &mut SessionState, sql: &str| engine.execute_in_session_strict(s, sql).unwrap();
        run(&mut s, "DECLARE @x int=7; DECLARE @t TABLE(id int); INSERT @t VALUES(11); CREATE TABLE #t(id int); INSERT #t VALUES(13)");
        for (prefix, suffix) in [("EXEC(N'", "')"), ("EXEC sp_executesql N'", "'")] {
            for (stmt, numero) in [("SELECT @x", 137), ("SELECT id FROM @t", 208)] {
                let sql = format!("{prefix}{stmt}{suffix}");
                assert_eq!(classify_error(&engine.execute_in_session_strict(&mut s, &sql).unwrap_err()).0, numero, "{sql}");
            }
            let sql = format!("{prefix}DECLARE @x int=2; DECLARE @local TABLE(id int); INSERT @local VALUES(1); SELECT id FROM #t{suffix}");
            assert_eq!(run(&mut s, &sql).rows, [["13"]]);
            assert_eq!(run(&mut s, "SELECT @x; SELECT id FROM @t").result_sets[0].rows[0][0].to_i64().unwrap(), 7);
            assert!(!s.temp_tables.contains_key("@local"));
        }
        assert_eq!(run(&mut s, "EXEC sp_executesql N'SET @o=@v+1', N'@v int,@o int OUTPUT', @v=17, @o=@x OUTPUT; SELECT @x").rows, [["18"]]);
        run(&mut s, "CREATE TYPE TipoProva AS TABLE(id int)");
        assert_eq!(run(&mut s, "DECLARE @origem TipoProva; INSERT @origem VALUES(19); \
            EXEC sp_executesql N'SELECT id FROM @destino', N'@destino dbo.TipoProva READONLY', @origem").rows, [["19"]]);
        assert_eq!(run(&mut s, "EXEC sp_executesql N'SELECT id FROM @origem', N'@origem dbo.TipoProva READONLY', @origem").rows, [["19"]]);
        let mut tvp = b"\x01CASTVP\x01\x01\x00\x01\x01\x02\x00\x00\x00".to_vec();
        tvp.extend_from_slice(b"23\x00");
        let args = [
            (Some("@stmt".into()), SqlValue::String("SELECT id FROM @entrada".into()), false),
            (Some("@params".into()), SqlValue::String("@entrada dbo.TipoProva READONLY".into()), false),
            (Some("@entrada".into()), SqlValue::Bytes(tvp), false),
        ];
        assert_eq!(engine.execute_rpc(&mut s, "sp_executesql", &args).unwrap().rows, [["23"]]);
        assert_eq!(run(&mut s, "DECLARE cur CURSOR GLOBAL FOR SELECT id FROM #t; OPEN cur; \
            EXEC(N'DECLARE @v int; FETCH NEXT FROM cur INTO @v; SELECT @@FETCH_STATUS'); SELECT @@FETCH_STATUS").rows, [["0"]]);
    }

    #[test]
    fn session_context_atravessa_modulos() {
        let engine = Engine::open(temp_engine_dir("contexto_modulos")).unwrap();
        let mut s = engine.new_session();
        let run = |s: &mut SessionState, sql: &str| engine.execute_in_session_strict(s, sql).unwrap();
        run(&mut s, "EXEC sp_set_session_context N'chave', N'fora'");
        run(&mut s, "CREATE PROCEDURE p AS EXEC sp_set_session_context N'chave', N'procedure'; SELECT SESSION_CONTEXT(N'chave')");
        run(&mut s, "CREATE FUNCTION f() RETURNS nvarchar(30) AS BEGIN RETURN SESSION_CONTEXT(N'chave') END");
        assert_eq!(run(&mut s, "EXEC sp_executesql N'SELECT SESSION_CONTEXT(N''chave''); EXEC sp_set_session_context N''chave'', N''sp'''").rows, [["fora"]]);
        assert_eq!(run(&mut s, "SELECT dbo.f()").rows, [["sp"]]);
        assert_eq!(run(&mut s, "EXEC p").rows, [["procedure"]]);
        assert_eq!(run(&mut s, "SELECT SESSION_CONTEXT(N'chave')").rows, [["procedure"]]);
        assert!(engine.execute_in_session_strict(&mut s, "EXEC(N'EXEC sp_set_session_context N''chave'', N''erro''; THROW 50000, ''teste'', 1')").is_err());
        assert_eq!(run(&mut s, "SELECT SESSION_CONTEXT(N'chave')").rows, [["erro"]]);
        engine.reset_session(&mut s, false, "master").unwrap();
        assert!(run(&mut s, "SELECT SESSION_CONTEXT(N'chave')").typed_rows[0][0].is_null());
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
        assert!(r.typed_rows[0][11].is_null());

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
    fn connectionproperty_devolve_null_na_aplicacao_raft() {
        let engine = Engine::open(temp_engine_dir("connectionproperty_raft")).unwrap();
        let mut session = engine.new_session();
        engine.diag.register_connection(cassql_diag::ConnectionInfo {
            session_id: session.session_id.into(), client_net_address: "127.0.0.1".into(),
            client_tcp_port: Some(12345), local_net_address: Some("127.0.0.1".into()), local_tcp_port: 1433,
            protocol_version: "7.4".into(), encrypt_option: false, connect_time: Utc::now(),
            num_reads: 0, num_writes: 0, auth_scheme: "SQL".into(),
        });
        let sql = "SELECT CONNECTIONPROPERTY('client_net_address')";
        assert_eq!(engine.execute_in_session_strict(&mut session, sql).unwrap().rows, [["127.0.0.1"]]);
        let r = cassql_core::det::scope(cassql_core::det::DetSeed::fresh(), || engine.execute_in_session_strict(&mut session, sql)).unwrap();
        assert!(r.typed_rows[0][0].is_null());
        engine.close_session(&mut session);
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
        assert!(conns.typed_rows[0][11].is_null());
        assert!(conns.typed_rows[0][12].is_null());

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
    fn merge_dispara_gatilhos_por_acao() {
        let mut e = Engine::open(temp_engine_dir("merge_gatilhos")).unwrap();
        let mut s = e.new_session();
        for sql in ["CREATE TABLE t(id int PRIMARY KEY, v int, w int); INSERT t VALUES (1, 1, 1), (2, 2, 2); \
            CREATE TABLE aud(acao varchar(10), total int, inseridas int, apagadas int)",
            "CREATE TRIGGER tri ON t AFTER INSERT AS INSERT aud SELECT 'I', @@ROWCOUNT, (SELECT COUNT(*) FROM inserted), (SELECT COUNT(*) FROM deleted)",
            "CREATE TRIGGER trd ON t AFTER DELETE AS INSERT aud SELECT 'D', @@ROWCOUNT, (SELECT COUNT(*) FROM inserted), (SELECT COUNT(*) FROM deleted)",
            "CREATE TRIGGER tru ON t AFTER UPDATE AS IF UPDATE(v) AND UPDATE(w) INSERT aud SELECT 'U', @@ROWCOUNT, (SELECT COUNT(*) FROM inserted), (SELECT COUNT(*) FROM deleted)",
            "MERGE t USING (SELECT 1 AS id UNION ALL SELECT 3 UNION ALL SELECT 4) s ON t.id=s.id \
            WHEN MATCHED THEN UPDATE SET v=9 WHEN NOT MATCHED THEN INSERT VALUES(s.id, 8, 8) \
            WHEN NOT MATCHED BY SOURCE AND t.id=2 THEN DELETE WHEN NOT MATCHED BY SOURCE THEN UPDATE SET w=7;"] {
            e.execute_in_session_strict(&mut s, sql).unwrap();
        }
        assert_eq!(e.execute("SELECT * FROM aud ORDER BY acao").unwrap().rows,
            [["D", "4", "0", "1"], ["I", "4", "2", "0"], ["U", "4", "1", "1"]]);
    }

    #[test]
    fn merge_com_gatilho_que_falha_volta_inteiro() {
        let e = Engine::open(temp_engine_dir("merge_gatilho_erro")).unwrap();
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE TABLE t(id int PRIMARY KEY, v int); INSERT t VALUES(1, 1); CREATE TABLE aud(id int)").unwrap();
        let merge = "MERGE t USING (SELECT 1 AS id UNION ALL SELECT 2) s ON t.id=s.id \
            WHEN MATCHED THEN UPDATE SET v=9 WHEN NOT MATCHED THEN INSERT VALUES(s.id,9);";
        for (comando, numero) in [("RAISERROR('recusado',16,1)", 50000), ("ROLLBACK TRANSACTION", 3609)] {
            e.execute_in_session_strict(&mut s, &format!("CREATE OR ALTER TRIGGER falha ON t AFTER UPDATE AS BEGIN INSERT aud VALUES (1); {comando}; END")).unwrap();
            for explicita in [false, true] {
                if explicita { e.execute_in_session_strict(&mut s, "BEGIN TRAN").unwrap(); }
                let erro = e.execute_in_session_strict(&mut s, merge).unwrap_err();
                assert_eq!(classify_error(&erro).0, numero);
                assert_eq!(e.execute_in_session_strict(&mut s, "SELECT id, v FROM t ORDER BY id").unwrap().rows, [["1", "1"]]);
                assert_eq!(e.execute_in_session_strict(&mut s, "SELECT COUNT(*) FROM aud").unwrap().rows, [["0"]]);
                if s.current_txn.is_some() { e.execute_in_session_strict(&mut s, "ROLLBACK").unwrap(); }
            }
        }
    }

    #[test]
    fn merge_instead_of_em_todas_ou_nenhuma() {
        let mut e = Engine::open(temp_engine_dir("merge_instead_of")).unwrap();
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE TABLE t(id int PRIMARY KEY, v int CHECK(v > 0)); INSERT t VALUES(1,1); CREATE TABLE aud(id int)").unwrap();
        e.execute_in_session_strict(&mut s, "CREATE TRIGGER tiu ON t INSTEAD OF UPDATE AS INSERT aud SELECT v FROM inserted").unwrap();
        let merge = "MERGE t USING (SELECT 1 AS id UNION ALL SELECT 2) s ON t.id=s.id \
            WHEN MATCHED THEN UPDATE SET v=-1 WHEN NOT MATCHED THEN INSERT VALUES(s.id,-2);";
        assert_eq!(classify_error(&e.execute_in_session_strict(&mut s, merge).unwrap_err()).0, 5316);
        assert_eq!(e.execute("SELECT COUNT(*) FROM aud").unwrap().rows, [["0"]]);
        let mut holder = e.new_session();
        e.execute_in_session_strict(&mut holder, "BEGIN TRANSACTION; UPDATE t SET v=v").unwrap();
        e.execute_in_session_strict(&mut s, "SET LOCK_TIMEOUT 0").unwrap();
        let locked_error = e.execute_in_session_strict(&mut s, merge).unwrap_err();
        e.execute_in_session_strict(&mut holder, "ROLLBACK").unwrap();
        assert_eq!(classify_error(&locked_error).0, 5316);
        assert_eq!(e.execute("SELECT id, v FROM t ORDER BY id").unwrap().rows, [["1", "1"]]);
        assert_eq!(e.execute("SELECT COUNT(*) FROM aud").unwrap().rows, [["0"]]);
        e.execute_in_session_strict(&mut s, "CREATE TRIGGER tii ON t INSTEAD OF INSERT AS INSERT aud SELECT v FROM inserted").unwrap();
        e.execute_in_session_strict(&mut s, merge).unwrap();
        assert_eq!(e.execute("SELECT id, v FROM t ORDER BY id").unwrap().rows, [["1", "1"]]);
        assert_eq!(e.execute("SELECT id FROM aud ORDER BY id").unwrap().rows, [["-2"], ["-1"]]);
    }

    #[test]
    fn merge_recusa_a_mesma_linha_duas_vezes() {
        let mut e = Engine::open(temp_engine_dir("merge_duplicado")).unwrap();
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE TABLE t(id int PRIMARY KEY, v int); INSERT t VALUES(1,1)").unwrap();
        let sql = "MERGE t USING (SELECT 1 AS id, 2 AS v UNION ALL SELECT 1, 3) s ON t.id=s.id";
        for acao in ["UPDATE SET v=s.v", "DELETE"] {
            let erro = e.execute_in_session_strict(&mut s, &format!("{sql} WHEN MATCHED THEN {acao};")).unwrap_err();
            assert_eq!(classify_error(&erro).0, 8672);
            assert_eq!(e.execute("SELECT id, v FROM t").unwrap().rows, [["1", "1"]]);
        }
        e.execute_in_session_strict(&mut s, &format!("{sql} WHEN MATCHED AND s.v=3 THEN UPDATE SET v=s.v;")).unwrap();
        assert_eq!(e.execute("SELECT id, v FROM t").unwrap().rows, [["1", "3"]]);
    }

    #[test]
    fn merge_em_tabela_temporaria() {
        let e = Engine::open(temp_engine_dir("merge_temp")).unwrap();
        for (preparo, tabela) in [("CREATE TABLE t", "t"), ("CREATE TABLE #t", "#t"), ("DECLARE @t TABLE", "@t")] {
            let mut s = e.new_session();
            let sql = format!("{preparo}(id int IDENTITY PRIMARY KEY, k int UNIQUE, v int DEFAULT 7); \
                INSERT {tabela}(k,v) VALUES (1,1),(2,2),(3,3); DECLARE @aud TABLE(acao varchar(10), k int); \
                MERGE {tabela} AS t USING (SELECT 1 AS k UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6) AS s \
                ON t.k=s.k WHEN MATCHED AND t.k=1 THEN UPDATE SET v=9 WHEN NOT MATCHED THEN INSERT (k) VALUES(s.k) \
                WHEN NOT MATCHED BY SOURCE THEN DELETE OUTPUT $action, COALESCE(inserted.k,deleted.k) INTO @aud; \
                SELECT @@ROWCOUNT; SELECT id,k,v FROM {tabela} ORDER BY k; SELECT acao,k FROM @aud ORDER BY k");
            let result = e.execute_in_session_strict(&mut s, &sql).unwrap();
            let rows = |i: usize| result.result_sets[i].rows.iter().map(|r| r.iter().map(SqlValue::to_string_repr).collect::<Vec<_>>()).collect::<Vec<_>>();
            assert_eq!(rows(0), [["5"]], "{tabela}");
            assert_eq!(rows(1), [["1", "1", "9"], ["3", "3", "3"], ["4", "4", "7"], ["5", "5", "7"], ["6", "6", "7"]], "{tabela}");
            assert_eq!(rows(2), [["UPDATE", "1"], ["DELETE", "2"], ["INSERT", "4"], ["INSERT", "5"], ["INSERT", "6"]], "{tabela}");
            let own = format!("MERGE {tabela} AS t USING {tabela} AS s ON t.id=s.id WHEN MATCHED THEN UPDATE SET k=7-t.k; \
                SELECT k FROM {tabela} ORDER BY k");
            if tabela != "t" {
                assert_eq!(e.execute_in_session_strict(&mut s, &own).unwrap().rows, [["1"], ["2"], ["3"], ["4"], ["6"]]);
            }
            e.close_session(&mut s);
        }
    }

    #[test]
    fn merge_temporario_que_falha_nao_muda_nada() {
        let e = Engine::open(temp_engine_dir("merge_temp_erro")).unwrap();
        for (preparo, tabela) in [("CREATE TABLE #t", "#t"), ("DECLARE @t TABLE", "@t")] {
            let mut s = e.new_session();
            e.execute_in_session_strict(&mut s, &format!("{preparo}(id int PRIMARY KEY, v int NOT NULL UNIQUE CHECK(v > 0)); \
                INSERT {tabela} VALUES(1,1),(2,2)")).unwrap();
            for (expressao, erro) in [("NULL", 515), ("-1", 547), ("3", 2627), ("1/0", 8134)] {
                let sql = format!("MERGE {tabela} t USING (SELECT 1 AS id UNION ALL SELECT 2) s ON t.id=s.id \
                    WHEN MATCHED THEN UPDATE SET v=CASE WHEN s.id=1 THEN 3 ELSE {expressao} END;");
                assert_eq!(classify_error(&e.execute_in_session_strict(&mut s, &sql).unwrap_err()).0, erro, "{tabela} {expressao}");
                assert_eq!(e.execute_in_session_strict(&mut s, &format!("SELECT * FROM {tabela} ORDER BY id")).unwrap().rows,
                    [["1", "1"], ["2", "2"]]);
            }
            let sql = format!("MERGE {tabela} t USING (SELECT 1 AS id UNION ALL SELECT 1) s ON t.id=s.id WHEN MATCHED THEN DELETE;");
            assert_eq!(classify_error(&e.execute_in_session_strict(&mut s, &sql).unwrap_err()).0, 8672);
            assert_eq!(e.execute_in_session_strict(&mut s, &format!("SELECT * FROM {tabela} ORDER BY id")).unwrap().rows,
                [["1", "1"], ["2", "2"]]);
            let saida = format!("DECLARE @saida TABLE(v tinyint); MERGE {tabela} t USING (SELECT 1 AS id) s ON t.id=s.id \
                WHEN MATCHED THEN UPDATE SET v=300 OUTPUT inserted.v INTO @saida;");
            assert_eq!(classify_error(&e.execute_in_session_strict(&mut s, &saida).unwrap_err()).0, 220);
            assert_eq!(e.execute_in_session_strict(&mut s, &format!("SELECT * FROM {tabela} ORDER BY id")).unwrap().rows,
                [["1", "1"], ["2", "2"]]);
            e.close_session(&mut s);
        }
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE PROCEDURE merge_temp AS BEGIN CREATE TABLE #t(id int PRIMARY KEY); \
            MERGE #t t USING (SELECT 1 AS id) s ON t.id=s.id WHEN NOT MATCHED THEN INSERT VALUES(s.id); SELECT id FROM #t; END").unwrap();
        assert_eq!(e.execute_in_session_strict(&mut s, "EXEC merge_temp").unwrap().rows, [["1"]]);
        e.execute_in_session_strict(&mut s, "DECLARE @t TABLE(id int PRIMARY KEY); BEGIN TRAN").unwrap();
        let tid = s.current_txn.unwrap();
        e.txn.lock().unwrap().mark_uncommittable(tid).unwrap();
        let r = e.execute_in_session_strict(&mut s, "BEGIN TRY THROW 50000, 'teste', 1; END TRY BEGIN CATCH \
            SELECT XACT_STATE(); MERGE @t t USING (SELECT 1 AS id) s ON t.id=s.id WHEN NOT MATCHED THEN INSERT VALUES(s.id); \
            ROLLBACK; SELECT id FROM @t; END CATCH").unwrap();
        assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), -1);
        assert_eq!(r.result_sets[1].rows[0][0].to_i64().unwrap(), 1);
    }

    #[test]
    fn permissao_com_erro_nao_grava_parte() {
        let e = Engine::open(temp_engine_dir("perm_escopo_misto")).unwrap();
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE LOGIN x WITH PASSWORD = 'Senha!Forte123'").unwrap();
        for (sql, erro) in [
            ("GRANT CREATE TABLE, VIEW SERVER STATE TO x", 4620),
            ("GRANT VIEW SERVER STATE, CREATE TABLE TO x", 4620),
            ("GRANT VIEW SERVER STATE TO x, ninguem", 15151),
        ] {
            assert_eq!(classify_error(&e.execute_in_session_strict(&mut s, sql).unwrap_err()).0, erro, "{sql}");
            let rows = e.execute_in_session_strict(&mut s,
                "SELECT COUNT(*) FROM sys.server_permissions WHERE permission_name = 'VIEW SERVER STATE'").unwrap().rows;
            assert_eq!(rows, [["0"]], "{sql}");
        }
    }

    #[test]
    fn condenada_nao_grava_pelo_output_into() {
        let e = Engine::open(temp_engine_dir("condenada_output")).unwrap();
        let mut s = e.new_session();
        e.execute_in_session_strict(&mut s, "CREATE TABLE comum(id int IDENTITY, v int); CREATE TABLE dbo.[@c](id int IDENTITY, v int); CREATE TABLE #temp(v int); \
            DECLARE @t TABLE(v int); DECLARE @t2 TABLE(v int); INSERT @t VALUES (1)").unwrap();
        let comandos = |destino: &str| [
            format!("INSERT @t OUTPUT inserted.v INTO {destino} VALUES (2)"),
            format!("UPDATE @t SET v = v OUTPUT inserted.v INTO {destino}"),
            format!("DELETE @t OUTPUT deleted.v INTO {destino}"),
            format!("MERGE @t t USING (SELECT 3 AS v) s ON t.v = s.v WHEN NOT MATCHED THEN INSERT VALUES (s.v) OUTPUT inserted.v INTO {destino};"),
        ];
        let mut condenada = |sql: &str| {
            e.execute_in_session_strict(&mut s, "BEGIN TRAN").unwrap();
            e.txn.lock().unwrap().mark_uncommittable(s.current_txn.unwrap()).unwrap();
            let r = e.execute_in_session_strict(&mut s, sql).map_or_else(|e| classify_error(&e).0, |_| 0);
            if s.current_txn.is_some() {
                e.execute_in_session_strict(&mut s, "ROLLBACK").unwrap();
            }
            r
        };
        for destino in ["#temp", "comum(v)", "dbo.[@c](v)"] {
            for sql in comandos(destino) {
                assert_eq!(condenada(&sql), 3930, "{sql}");
            }
        }
        for sql in comandos("@t2") {
            assert_eq!(condenada(&sql), 3998, "{sql}");
        }
        assert_eq!(e.execute_in_session_strict(&mut s, "SELECT COUNT(*) FROM @t2").unwrap().rows, [["6"]]);
        assert_eq!(e.execute_in_session_strict(&mut s, "SELECT COUNT(*) FROM #temp").unwrap().rows, [["0"]]);
        for tabela in ["comum", "dbo.[@c]"] {
            e.execute_in_session_strict(&mut s, &format!("INSERT {tabela}(v) VALUES (0)")).unwrap();
            assert_eq!(e.execute_in_session_strict(&mut s, &format!("SELECT id FROM {tabela}")).unwrap().rows, [["1"]], "{tabela}");
        }
    }

    /// A trava de arquivo faz a gravação do WAL falhar, depois de o gerenciador já ter abortado a transação.
    #[test]
    #[cfg(windows)]
    fn rollback_com_falha_no_log_reflete_o_gerenciador() {
        let dir = temp_engine_dir("rollback_wal_falho");
        let e = Engine::open(dir.clone()).unwrap();
        let (mut s, mut outra) = (e.new_session(), e.new_session());
        e.execute_in_session_strict(&mut s, "CREATE TABLE t(v int)").unwrap();
        e.execute_in_session_strict(&mut outra, "BEGIN TRAN").unwrap();
        e.execute_in_session_strict(&mut s, "BEGIN TRAN; BEGIN TRAN; INSERT t VALUES (1)").unwrap();
        let tid = s.current_txn.unwrap();
        let trava = std::fs::OpenOptions::new().write(true).open(dir.join("caswal.log")).unwrap();
        trava.try_lock().unwrap();
        e.execute_in_session_strict(&mut s, "ROLLBACK").unwrap_err();
        assert_eq!(e.txn.lock().unwrap().state(tid), Some(cassql_txn::TxnState::Aborted));
        assert_eq!((s.current_txn, s.trancount), (None, 0));
        // Com o log já falho, a falha vem antes do aborto: a transação segue aberta.
        e.execute_in_session_strict(&mut outra, "ROLLBACK").unwrap_err();
        assert_eq!((outra.current_txn.is_some(), outra.trancount), (true, 1));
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
        eng.next_spid.store(31_000, Ordering::Relaxed); // idem: cancela a própria sessão no fim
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

    /// Na pilha das threads do servidor (`thread_stack_size` em cassql-server): sem otimização, 256 níveis não cabem nos 2 MiB de um teste.
    #[test]
    fn test_eval_expr_recursion_guard_returns_8631() {
        std::thread::Builder::new().stack_size(16 * 1024 * 1024).spawn(eval_expr_recursion_guard).unwrap().join().unwrap();
    }

    fn eval_expr_recursion_guard() {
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

    /// COR-51: o banco recriado com o nome de um apagado nasce MULTI_USER e READ_WRITE, e continua assim depois de um ALTER e de reabrir.
    /// `{bak}` em `refaz` é o backup de um banco vazio.
    fn banco_recriado_nasce_limpo(estado: &str, refaz: &str) {
        let dir = temp_engine_dir("banco_recriado");
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE LOGIN comum WITH PASSWORD = 'StrongUser!2026'").unwrap();
        eng.execute("CREATE DATABASE z").unwrap();
        eng.execute(&format!("ALTER DATABASE z SET {estado}")).unwrap();
        if refaz.contains("{bak}") {
            let bak = dir.join("vazio.bak").display().to_string();
            eng.execute(&format!("CREATE DATABASE vazio; BACKUP DATABASE vazio TO DISK = '{bak}'")).unwrap();
            eng.execute(&refaz.replace("{bak}", &bak)).unwrap();
        } else {
            let apagado = eng.execute(refaz);
            assert_eq!(apagado.is_ok(), !refaz.contains("nao_existe"), "{apagado:?}");
            eng.execute("CREATE DATABASE z").unwrap();
        }
        let confere = |eng: &Engine, quando: &str| {
            let mut sa = eng.new_session();
            eng.execute_in_session_strict(&mut sa, "USE z").unwrap();
            let mut comum = eng.new_session();
            comum.login_name = "comum".into();
            for sql in ["USE z", "INSERT dbo.t VALUES (1)"] {
                eng.execute_in_session_strict(&mut comum, sql).unwrap_or_else(|e| panic!("{estado}, {quando}, {sql}: {e:?}"));
            }
            let r = eng.execute_in_session_strict(&mut sa, "SELECT user_access_desc, is_read_only FROM sys.databases WHERE name = 'z'").unwrap();
            assert_eq!(r.rows, vec![vec!["MULTI_USER", "0"]], "{estado}, {quando}");
            eng.close_session(&mut comum);
            eng.close_session(&mut sa);
        };
        eng.execute("USE z; CREATE TABLE dbo.t(a int); CREATE USER comum FOR LOGIN comum; GRANT INSERT ON dbo.t TO comum; USE master").unwrap();
        confere(&eng, "depois do CREATE");
        eng.execute("ALTER DATABASE z SET RECOVERY SIMPLE").unwrap();
        confere(&eng, "depois do ALTER");
        drop(eng);
        confere(&Engine::open(dir.clone()).unwrap(), "depois de reabrir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn banco_recriado_nao_herda_single_user() {
        banco_recriado_nasce_limpo("SINGLE_USER", "DROP DATABASE z");
    }

    #[test]
    fn banco_recriado_nao_herda_restricted_user() {
        banco_recriado_nasce_limpo("RESTRICTED_USER", "DROP DATABASE IF EXISTS [Z ]");
    }

    #[test]
    fn banco_recriado_nao_herda_read_only() {
        banco_recriado_nasce_limpo("READ_ONLY", "DROP DATABASE z");
    }

    /// O segundo nome falha, mas o primeiro banco já foi apagado.
    #[test]
    fn banco_recriado_nao_herda_de_drop_que_falha_no_segundo() {
        banco_recriado_nasce_limpo("SINGLE_USER", "DROP DATABASE z, nao_existe");
    }

    #[test]
    fn banco_restaurado_por_cima_nao_herda_o_acesso() {
        for estado in ["SINGLE_USER", "RESTRICTED_USER", "READ_ONLY"] {
            banco_recriado_nasce_limpo(estado, "RESTORE DATABASE z FROM DISK = '{bak}' WITH REPLACE");
        }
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

    /// O lote em execução para no KILL: nada depois dele é gravado, nem por CATCH, e a transação aberta é desfeita.
    #[test]
    fn kill_interrompe_lote_em_execucao() {
        let dir = temp_engine_dir("kill_running");
        let eng = std::sync::Arc::new(Engine::open(dir.clone()).unwrap());
        let mut admin = eng.new_session();
        eng.execute_in_session(&mut admin, "CREATE DATABASE kill_run").unwrap();
        eng.execute_in_session(&mut admin, "CREATE TABLE kill_run.dbo.t(id int)").unwrap();
        eng.execute_in_session(&mut admin, "EXEC sp_getapplock 'kill_run', 'Exclusive', 'Session', 0").unwrap();
        for sql in [
            "EXEC sp_getapplock 'kill_run', 'Exclusive', 'Session', 30000; INSERT dbo.t VALUES(6)",
            "WAITFOR DELAY '00:00:30'; INSERT dbo.t VALUES(1)",
            "BEGIN TRY WAITFOR DELAY '00:00:30' END TRY BEGIN CATCH INSERT dbo.t VALUES(2) END CATCH; INSERT dbo.t VALUES(3)",
            "BEGIN TRAN; INSERT dbo.t VALUES(4); WAITFOR DELAY '00:00:30'; COMMIT",
            "DECLARE @i int = 0; WHILE @i < 90000 SET @i = @i + 1; WAITFOR DELAY '00:00:30'; INSERT dbo.t VALUES(5)",
        ] {
            let mut held = eng.new_session();
            let spid = held.session_id;
            eng.execute_in_session(&mut held, "USE kill_run").unwrap();
            let worker = eng.clone();
            let running = std::thread::spawn(move || {
                let result = worker.execute_in_session(&mut held, sql);
                worker.close_session(&mut held);
                result
            });
            std::thread::sleep(std::time::Duration::from_millis(400));
            let started = std::time::Instant::now();
            eng.execute_in_session(&mut admin, &format!("KILL {spid}")).unwrap();
            let result = running.join().unwrap();
            assert!(matches!(result, Err(CasError::Sql { number: 596, .. })), "{sql}: {result:?}");
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "{sql}: {:?}", started.elapsed());
            let count = eng.execute_in_session(&mut admin, "SELECT COUNT(*) FROM kill_run.dbo.t").unwrap();
            assert_eq!(count.rows[0][0], "0", "{sql}");
        }
        assert!(!eng.diag.killed_in_database("kill_run"));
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

    /// COR-64: o laço não tem limite de voltas, e sim o lote inteiro um teto de resultados e mensagens (2.000 nos testes).
    #[test]
    fn teto_de_resultados_do_lote() {
        let dir = temp_engine_dir("teto_resultados");
        let engine = Engine::open(dir.clone()).unwrap();
        let mut s = engine.new_session();
        let ver = |s: &mut SessionState, sql: &str| {
            engine.execute_in_session_strict(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
        };
        const MIL_E_QUINHENTOS: &str = "DECLARE @k int = 0; WHILE @k < 1500 BEGIN SET @k += 1; PRINT @k END";
        ver(&mut s, "CREATE TABLE t(id int)");
        ver(&mut s, "CREATE PROCEDURE uma AS PRINT 'x'");
        ver(&mut s, "CREATE PROCEDURE varias AS SELECT 1; PRINT 'a'; PRINT 'b'; PRINT 'c'; PRINT 'd'; PRINT 'e'; PRINT 'f'; PRINT 'g'; PRINT 'h'; PRINT 'i'");
        ver(&mut s, "CREATE FUNCTION dbo.dez() RETURNS int AS BEGIN DECLARE @t TABLE(v int), @i int = 0; WHILE @i < 10 BEGIN SET @i += 1; INSERT @t VALUES (@i) END; RETURN (SELECT COUNT(*) FROM @t) END");
        ver(&mut s, &format!("CREATE PROCEDURE parte AS {MIL_E_QUINHENTOS}"));
        ver(&mut s, "CREATE PROCEDURE sem_fim AS INSERT t VALUES (1); WHILE 1 = 1 PRINT 'x'; INSERT t VALUES (2)");
        let texto = MIL_E_QUINHENTOS;
        let mut errados = Vec::new();
        for (sql, numero, linhas, transacao) in [
            ("WHILE 1 = 1 PRINT 'x'; INSERT t VALUES (1)".to_string(), 701, "", "0,0"),
            ("WHILE 1 = 1 SELECT 1; INSERT t VALUES (1)".into(), 701, "", "0,0"),
            ("DECLARE @t TABLE(v int); WHILE 1 = 1 UPDATE @t SET v = 1; INSERT t VALUES (1)".into(), 701, "", "0,0"),
            ("volta: PRINT 'x'; GOTO volta; INSERT t VALUES (1)".into(), 701, "", "0,0"),
            ("DECLARE @i int; WHILE 1 = 1 BEGIN SET @i = 0; WHILE @i < 10 BEGIN SET @i += 1; PRINT 'x' END END; INSERT t VALUES (1)".into(), 701, "", "0,0"),
            // Soma o que as chamadas produzem.
            ("WHILE 1 = 1 EXEC uma; INSERT t VALUES (1)".into(), 701, "", "0,0"),
            ("EXEC parte; INSERT t VALUES (1); EXEC parte; INSERT t VALUES (2)".into(), 701, "1", "0,0"),
            (format!("EXEC ('{texto}'); INSERT t VALUES (1); EXEC ('{texto}'); INSERT t VALUES (2)"), 701, "1", "0,0"),
            (format!("EXEC sp_executesql N'{texto}'; INSERT t VALUES (1); EXEC sp_executesql N'{texto}'; INSERT t VALUES (2)"), 701, "1", "0,0"),
            // No TRY o CATCH roda inteiro, sem esbarrar no teto.
            ("BEGIN TRY BEGIN TRAN; INSERT t VALUES (1); WHILE 1 = 1 PRINT 'x'; COMMIT END TRY BEGIN CATCH PRINT 'y'; IF ERROR_NUMBER() = 701 ROLLBACK; INSERT t VALUES (2) END CATCH; INSERT t VALUES (3)".into(), 0, "2;3", "0,0"),
            ("BEGIN TRY EXEC sem_fim END TRY BEGIN CATCH EXEC uma; INSERT t VALUES (ERROR_NUMBER()) END CATCH".into(), 0, "1;701", "0,0"),
            ("WHILE 1 = 1 BEGIN BEGIN TRY WHILE 1 = 1 PRINT 'x' END TRY BEGIN CATCH INSERT t VALUES (1) END CATCH END; INSERT t VALUES (2)".into(), 701, "1", "0,0"),
            ("BEGIN TRAN; INSERT t VALUES (1); WHILE 1 = 1 PRINT 'x'; COMMIT".into(), 701, "1", "1,1"),
            ("SET XACT_ABORT ON; BEGIN TRAN; INSERT t VALUES (1); WHILE 1 = 1 PRINT 'x'; COMMIT".into(), 701, "", "0,0"),
            // O salto para a frente, como o do tratamento de erro, continua com o teto já atingido.
            ("DECLARE @i int = 0; WHILE @i < 2000 BEGIN SET @i += 1; PRINT 'x' END; GOTO fim; INSERT t VALUES (1); fim: INSERT t VALUES (2)".into(), 0, "2", "0,0"),
            // Sem resultado nem mensagem, as voltas não têm limite.
            ("SET NOCOUNT ON; DECLARE @i int = 0, @t TABLE(v int); INSERT @t VALUES (0); WHILE @i < 110000 BEGIN SET @i += 1; UPDATE @t SET v = @i END; INSERT t SELECT v FROM @t".into(), 0, "110000", "0,0"),
            ("DECLARE @i int = 0; volta: SET @i += 1; IF @i < 110000 GOTO volta; INSERT t VALUES (@i)".into(), 0, "110000", "0,0"),
            // O que a função e o INSERT ... EXEC descartam não conta.
            ("DECLARE @i int = 0, @x int; WHILE @i < 300 BEGIN SET @i += 1; SET @x = dbo.dez() END; INSERT t VALUES (@x)".into(), 0, "10", "0,0"),
            ("SET NOCOUNT ON; DECLARE @i int = 0, @r TABLE(v int); WHILE @i < 300 BEGIN SET @i += 1; INSERT @r EXEC varias END; INSERT t SELECT COUNT(*) FROM @r".into(), 0, "300", "0,0"),
            // O laço do CATCH que não acumula nada também roda.
            ("BEGIN TRY WHILE 1 = 1 PRINT 'x' END TRY BEGIN CATCH SET NOCOUNT ON; DECLARE @i int = 0; WHILE @i < 3 BEGIN SET @i += 1; INSERT t VALUES (7) END END CATCH".into(), 0, "7;7;7", "0,0"),
            ("volta: RAISERROR('x', 16, 1); GOTO volta; INSERT t VALUES (1)".into(), 701, "", "0,0"),
        ] {
            ver(&mut s, "DELETE t");
            let mut s = engine.new_session();
            let r = engine.execute_in_session(&mut s, &sql);
            if r.as_ref().is_err_and(|e| !e.to_string().contains("SET NOCOUNT ON")) {
                errados.push(format!("{sql}: sem a saída na mensagem"));
            }
            let ficou = (r.map_or_else(|e| classify_error(&e).0, |_| 0), ver(&mut s, "SELECT id FROM t"), ver(&mut s, "SELECT @@TRANCOUNT, XACT_STATE()"));
            if ficou != (numero, linhas.to_string(), transacao.to_string()) {
                errados.push(format!("{sql}: {ficou:?}"));
            }
            engine.close_session(&mut s);
        }
        for (xact_abort, linhas, transacao) in [("OFF", "0;1", "1,1"), ("ON", "", "0,0")] {
            ver(&mut s, &format!("DELETE t; SET XACT_ABORT {xact_abort}; BEGIN TRAN; INSERT t VALUES (0)"));
            let numero = engine.execute_rpc(&mut s, "sem_fim", &[]).map_or_else(|e| classify_error(&e).0, |_| 0);
            let ficou = (numero, ver(&mut s, "SELECT id FROM t"), ver(&mut s, "SELECT @@TRANCOUNT, XACT_STATE()"));
            if ficou != (701, linhas.to_string(), transacao.to_string()) {
                errados.push(format!("RPC, XACT_ABORT {xact_abort}: {ficou:?}"));
            }
            ver(&mut s, "IF @@TRANCOUNT > 0 ROLLBACK");
        }
        assert!(errados.is_empty(), "{} casos errados:\n{}", errados.len(), errados.join("\n"));
        engine.close_session(&mut s);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
