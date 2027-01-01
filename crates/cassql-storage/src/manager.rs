use crate::btree::{encode_key, BTreeIndex, IndexMeta, TextRows};
use crate::buffer_pool::{BufferPool, BufferPoolStats, PreWriteHook};
use crate::lob::{LobManager, LobPointer, MAX_INLINE_RECORD_SIZE};
use crate::page::{Page, RowId, PAGE_FLAG_LOB, PAGE_HEADER_SIZE, PAGE_SIZE, SLOT_FLAG_LOB_PTR, SLOT_SIZE};
use crate::{ColumnDef, StorageEngine, TableDef};
use cassql_core::{CasError, CasResult, TxnId};
use cassql_types::SqlValue;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCorruption {
    pub page_id: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub total_pages: u64,
    pub valid_pages: u64,
    pub corrupt_pages: Vec<PageCorruption>,
}

impl IntegrityReport {
    pub fn is_ok(&self) -> bool {
        self.corrupt_pages.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Catalog {
    tables: HashMap<String, TableMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TableMeta {
    columns: Vec<ColumnDefSer>,
    pages: Vec<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    free_pages: BTreeSet<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ColumnDefSer {
    name: String,
    type_name: String,
    nullable: bool,
}

impl From<&ColumnDef> for ColumnDefSer {
    fn from(c: &ColumnDef) -> Self {
        Self {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            nullable: c.nullable,
        }
    }
}

impl From<ColumnDefSer> for ColumnDef {
    fn from(c: ColumnDefSer) -> Self {
        Self {
            name: c.name,
            type_name: c.type_name,
            nullable: c.nullable,
        }
    }
}

/// Version of the encoded index keys. 2 = temporal values keyed in 100 ns ticks (before: microseconds).
/// 3 = as mesmas chaves; a 0.2.0, que grava 2, podia deixar vazio o índice de tabelas sadias depois de uma queda com outra ilegível.
const INDEX_KEY_FORMAT: u32 = 3;

#[derive(Debug, Serialize, Deserialize, Default)]
struct IndexStore {
    /// Absent (0) in files written before the tick format: the keys are rebuilt from the heap on open.
    #[serde(default)]
    format: u32,
    indexes: HashMap<String, BTreeIndex>,
}

// PERF: serializa os indices por referencia (antes: clone do mapa inteiro a cada save).
#[derive(Serialize)]
struct IndexStoreRef<'a> {
    format: u32,
    indexes: &'a HashMap<String, BTreeIndex>,
}

/// `None` para o que está ilegível no disco. Erro do sistema, como a gravação da página que sai do cache, não é isso.
pub fn readable<T>(read: CasResult<T>) -> CasResult<Option<T>> {
    match read {
        Err(error @ CasError::Io(_)) => Err(error),
        read => Ok(read.ok()),
    }
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> CasResult<()> {
    atomic_write_json_with_prefix(path, value, &[], false)
}

fn atomic_write_json_with_prefix<T: Serialize>(path: &Path, value: &T, prefix: &[u8], durable: bool) -> CasResult<()> {
    atomic_write(path, durable, |writer| {
        writer.write_all(prefix)?;
        serde_json::to_writer(writer, value).map_err(|error| {
            if error.is_io() { CasError::Io(error.into()) } else { CasError::Serde(error.to_string()) }
        })
    })
}

fn atomic_write(path: &Path, durable: bool, write: impl FnOnce(&mut BufWriter<std::fs::File>) -> CasResult<()>) -> CasResult<()> {
    // PERF: JSON compacto (o formato "pretty" multiplicava por ~10x o tamanho de indexes.json: 1 numero por linha).
    let tmp_path = path.with_extension("json.tmp");
    {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    if durable {
        cassql_core::replace::replace_file_durable(&tmp_path, path)?;
        #[cfg(not(windows))]
        std::fs::File::open(path.parent().unwrap())?.sync_all()?;
    } else {
        cassql_core::replace::replace_file(&tmp_path, path)?;
    }
    Ok(())
}

/// Índice transitório do heap físico. O consumidor escolhe as colunas e guarda só chaves e RowIds.
pub trait HeapIndex: Any + Send + Sync {
    /// `false` indica linha incompatível; nesse caso, o consumidor deve usar a varredura.
    fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool;
    fn remove(&mut self, rid: RowId);
}

struct CachedHeapIndex {
    version: u64,
    index: Box<dyn HeapIndex>,
}

pub struct StorageManager {
    recovery_required: bool,
    log_failed: Arc<AtomicBool>,
    data_dir: PathBuf,
    bp: Arc<Mutex<BufferPool>>,
    catalog: Catalog,
    catalog_format: u8,
    indexes: HashMap<String, BTreeIndex>,
    // PERF: persistencia adiada. Indices/catalogo de paginas so vao ao disco em checkpoint()/commit_flush()/Drop;
    // `indexes.dirty` (arquivo marcador) faz o open reconstruir os indices a partir do heap apos uma queda.
    catalog_dirty: bool,
    indexes_dirty: bool,
    // O slot conserva a imagem no disco; o mapa só identifica o dono durante a aplicação.
    delete_reservations: HashMap<TxnId, BTreeSet<RowId>>,
    // Páginas LOB das versões substituídas: até o fim da transação o disco ainda pode apontar para elas.
    replaced_lobs: Vec<(String, LobPointer)>,
    txn_lobs: HashMap<TxnId, Vec<(String, LobPointer)>>,
    freed_lob_pages: HashMap<String, BTreeSet<u64>>,
    empty_pages: HashMap<String, BTreeSet<u64>>,
    reuse_pages: bool,
    // Só em memória: o número decide quando propor o recolhimento, nunca quais páginas.
    emptied_pages: usize,
    // Tabelas com linha ou página ilegível: os índices delas estão incompletos e não podem ser usados.
    unreadable: BTreeSet<String>,
    // Tabelas em importação, com índices que ainda podem não ter todas as linhas: até lá o `indexes.dirty` não sai.
    importing: BTreeSet<String>,
    // Aberto com o `indexes.dirty` no disco: até o primeiro checkpoint ele cobre os índices criados e tirados.
    opened_dirty: bool,
    // Índices refeitos das linhas desde a abertura, para o log.
    rebuilt: BTreeSet<String>,
    // PERF: versao por tabela (contador global monotonico entre instancias) para caches derivados do executor.
    versions: HashMap<String, u64>,
    heap_indexes: HashMap<String, CachedHeapIndex>,
}

static TABLE_VERSION_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl StorageManager {
    /// RESTORE offline: marca o catálogo original sem abrir nem modificar o heap.
    pub fn mark_catalog_before_restore(data_dir: &Path) -> CasResult<()> {
        use cassql_core::version::{CATALOG_FORMAT, open_catalog_json};
        let reader = match open_catalog_json(data_dir)? {
            Some((0, reader)) => Some(reader),
            Some(_) => return Ok(()),
            None => None,
        };
        atomic_write(&data_dir.join("catalog.json"), true, |writer| {
            writer.write_all(&[0xFF, CATALOG_FORMAT])?;
            if let Some(mut reader) = reader {
                std::io::copy(&mut reader, writer)?;
            } else {
                writer.write_all(br#"{"tables":{}}"#)?;
            }
            Ok(())
        })
    }

    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        Self::open_with_buffer_pool(data_dir, 256)
    }

    pub fn open_with_buffer_pool(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        Self::open_impl(data_dir, buffer_pool_pages, false)
    }

    pub fn open_read_only_snapshot(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        Self::open_impl(data_dir, buffer_pool_pages, true)
    }

    fn open_impl(data_dir: PathBuf, buffer_pool_pages: usize, read_only: bool) -> CasResult<Self> {
        let (catalog_format, mut catalog): (_, Catalog) = match cassql_core::version::open_catalog_json(&data_dir)? {
            Some((format, reader)) => (format, serde_json::from_reader(reader)
                .map_err(|e| CasError::Storage(format!("catalog.json ilegível: {e}. Nada foi alterado; restaure o arquivo de uma cópia da pasta.")))?),
            None if !read_only => (0, Catalog::default()),
            None => return Err(CasError::Storage("Snapshot sem catalog.json.".into())),
        };
        let mut catalog_dirty = false;
        if catalog_format != 0 {
            let listed: BTreeSet<_> = catalog.tables.values().flat_map(|table| table.pages.iter().copied()).collect();
            for table in catalog.tables.values_mut() {
                let before = table.free_pages.len();
                table.free_pages.retain(|page| !listed.contains(page));
                catalog_dirty |= before != table.free_pages.len();
            }
        } else if catalog.tables.values().any(|table| !table.free_pages.is_empty()) {
            return Err(CasError::Storage("Lista de páginas livres sem marca no catálogo".into()));
        }
        let db_path = data_dir.join("casdata.db");
        let bp = if read_only {
            BufferPool::open_read_only(db_path, buffer_pool_pages.max(16))?
        } else {
            std::fs::create_dir_all(&data_dir)?;
            BufferPool::open(db_path, buffer_pool_pages.max(16))?
        };
        let indexes_path = data_dir.join("indexes.json");
        let index_store: IndexStore = if indexes_path.try_exists()? {
            let parsed = serde_json::from_slice(&std::fs::read(&indexes_path)?);
            if read_only || catalog_format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT { parsed? } else { parsed.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "indexes.json ilegível: os índices serão refeitos a partir das linhas");
                IndexStore::default()
            }) }
        } else {
            IndexStore::default()
        };
        // Indices gravados no formato antigo sao refeitos do heap uma unica vez.
        let old_keys = !index_store.indexes.is_empty() && index_store.format < INDEX_KEY_FORMAT;
        if old_keys && catalog_format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT {
            return Err(CasError::Storage("Índices SQL Raft V3 em formato legado.".into()));
        }
        let dirty = data_dir.join("indexes.dirty").try_exists()?;
        let mut sm = Self {
            recovery_required: read_only,
            log_failed: Arc::default(),
            data_dir,
            bp: Arc::new(Mutex::new(bp)),
            catalog,
            catalog_format,
            indexes: index_store.indexes,
            catalog_dirty,
            indexes_dirty: dirty,
            delete_reservations: HashMap::new(),
            replaced_lobs: Vec::new(),
            txn_lobs: HashMap::new(),
            freed_lob_pages: HashMap::new(),
            empty_pages: HashMap::new(),
            reuse_pages: false,
            emptied_pages: 0,
            unreadable: BTreeSet::new(),
            importing: BTreeSet::new(),
            opened_dirty: dirty,
            rebuilt: BTreeSet::new(),
            versions: HashMap::new(),
            heap_indexes: HashMap::new(),
        };
        if read_only && (old_keys || dirty) {
            return Err(CasError::Storage("Snapshot com índices pendentes ou em formato antigo.".into()));
        }
        if old_keys || dirty {
            // No disco antes de tudo: com tabela ilegível o marcador fica, e a próxima queda depende dele.
            sm.mark_indexes_dirty()?;
            // PERF: queda com indices nao gravados: reconstroi do heap (linhas em JSON; as demais sao ignoradas).
            sm.rebuild_indexes_from_heap(None)?;
        }
        Ok(sm)
    }

    /// Materializa somente páginas/metadados que o motor sabe estarem sujos.
    pub fn flush_verification_snapshot(&mut self) -> CasResult<()> {
        self.commit_flush()?;
        if self.indexes_dirty { self.save_indexes()?; }
        Ok(())
    }

    /// Os índices em memória estão à frente do `indexes.json`.
    pub fn indexes_pending(&self) -> bool { self.indexes_dirty }

    /// Grava em `writer` os índices em memória, sem tocar nos arquivos do motor.
    pub fn write_indexes(&self, writer: impl Write) -> CasResult<()> {
        let mut writer = BufWriter::with_capacity(1024 * 1024, writer);
        serde_json::to_writer(&mut writer, &IndexStoreRef { format: INDEX_KEY_FORMAT, indexes: &self.indexes })?;
        writer.flush()?;
        Ok(())
    }

    pub fn verify_index(&self, name: &str, mut check: impl FnMut() -> CasResult<()>) -> CasResult<()> {
        let index = self.indexes.get(name).ok_or_else(|| CasError::NotFound(name.into()))?;
        let mut rows = 0;
        self.for_each_row(&index.meta.table, |_, _| { check()?; rows += 1; Ok(()) })?;
        let pages: BTreeSet<_> = self.table_pages(&index.meta.table)?.into_iter().collect();
        let mut entries = 0usize;
        let mut previous_key = Vec::new();
        let mut row_ids = BTreeSet::new();
        index.try_for_each(|key, rid| {
            check()?;
            if entries == 0 || previous_key != key {
                if entries != 0 && previous_key.as_slice() > key {
                    return Err(CasError::Storage(format!("Índice '{name}' fora de ordem.")));
                }
                previous_key = key.to_vec();
                row_ids.clear();
            }
            let valid = if pages.contains(&rid.page_id) && row_ids.insert(rid) {
                self.get_row(rid)?.map(|raw| -> CasResult<bool> {
                    let values: Vec<SqlValue> = serde_json::from_slice(&raw)?;
                    Ok(encode_key(&Self::extract_index_key(&index.meta, &values)) == key)
                }).transpose()?.unwrap_or(false)
            } else { false };
            if !valid { return Err(CasError::Storage(format!("Índice '{name}' diverge do heap."))); }
            entries += 1;
            Ok(())
        })?;
        if rows != entries || entries != index.len() {
            return Err(CasError::Storage(format!("Índice '{name}' tem entradas excedentes.")));
        }
        Ok(())
    }


    pub fn require_recovery(&mut self) {
        self.recovery_required = true;
    }

    fn suspended(&self) -> bool {
        self.recovery_required || self.log_failed.load(Ordering::SeqCst)
    }

    pub fn ensure_writable(&self) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        if self.suspended() {
            return Err(CasError::Storage("Gravação suspensa até a recuperação do motor".into()));
        }
        Ok(())
    }

    /// Refaz os índices das tabelas de `only`, ou todos.
    pub fn rebuild_indexes_from_heap(&mut self, only: Option<&BTreeSet<String>>) -> CasResult<()> {
        let tables: Vec<String> = self
            .indexes
            .values()
            .map(|i| i.meta.table.clone())
            .filter(|t| only.is_none_or(|only| only.contains(t)))
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        if tables.is_empty() {
            return Ok(());
        }
        if only.is_some() {
            self.mark_indexes_dirty()?;
        }
        for (name, idx) in self.indexes.iter_mut().filter(|(_, idx)| tables.contains(&idx.meta.table)) {
            idx.clear();
            self.rebuilt.insert(name.clone());
        }
        for t in tables {
            if !self.catalog.tables.contains_key(&t) {
                continue;
            }
            let (rows, complete) = self.scan_readable_rows(&t)?;
            if complete {
                self.unreadable.remove(&t);
            } else {
                if cassql_core::det::is_raft_sql_v3() { return Err(CasError::Storage(format!("Heap ilegível ao recriar índices Raft de '{t}'."))); }
                // Fica vazio, e não com linhas a menos: a leitura por ele dá erro, e a próxima abertura tenta de novo.
                self.unreadable.insert(t.clone());
                self.heap_indexes.remove(&t);
                continue;
            }
            for (rid, raw) in rows {
                let vals = match serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                    Ok(values) => values,
                    Err(error) if cassql_core::det::is_raft_sql_v3() => return Err(error.into()),
                    Err(_) => continue,
                };
                for idx in self.indexes.values_mut() {
                    if idx.meta.table != t {
                        continue;
                    }
                    let inserted = idx.insert_unchecked(&Self::extract_index_key(&idx.meta, &vals), rid);
                    if cassql_core::det::is_raft_sql_v3() { inserted?; }
                }
            }
        }
        Ok(())
    }

    pub fn take_rebuilt_indexes(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.rebuilt)
    }

    pub fn is_unreadable(&self, table: &str) -> bool {
        self.unreadable.contains(table)
    }

    /// Linhas de `rows` que o índice não tem e entradas dele que não são de nenhuma delas.
    pub fn index_mismatches(&self, name: &str, rows: &[(RowId, Vec<u8>)]) -> CasResult<(usize, usize)> {
        let index = self.indexes.get(name).ok_or_else(|| CasError::NotFound(name.into()))?;
        let mut expected: HashMap<RowId, Vec<u8>> = rows.iter().filter_map(|(rid, raw)| {
            let vals = serde_json::from_slice::<Vec<SqlValue>>(raw).ok()?;
            Some((*rid, encode_key(&Self::extract_index_key(&index.meta, &vals))))
        }).collect();
        // A linha encontrada sai: repetida no índice, ela sobra, e o que restar é o que falta.
        let mut extra = 0;
        index.for_each(&mut |key, rid| if expected.get(&rid).is_some_and(|k| k == key) { expected.remove(&rid); } else { extra += 1 });
        Ok((expected.len(), extra))
    }

    /// Se falhar, fica pendente: o próximo COMMIT grava. Sem isso, as páginas novas de outra transação não chegariam ao arquivo.
    fn save_catalog(&mut self) -> CasResult<()> {
        self.save_catalog_format(self.catalog_format)
    }

    fn save_catalog_format(&mut self, format: u8) -> CasResult<()> {
        self.catalog_dirty = true;
        let header = [0xFF, format];
        let prefix = if format == 0 { &[][..] } else { &header[..] };
        atomic_write_json_with_prefix(&self.data_dir.join("catalog.json"), &self.catalog, prefix, format != 0 || self.catalog_format != 0)?;
        self.catalog_format = format;
        self.catalog_dirty = false;
        Ok(())
    }

    pub fn is_new_format(&self) -> bool {
        self.catalog_format != 0
    }

    pub fn raft_sql_v3_enabled(&self) -> bool {
        self.catalog_format == cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT
    }

    pub fn enable_raft_sql_v3(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.raft_sql_v3_enabled() {
            self.save_catalog_format(cassql_core::version::RAFT_SQL_V3_CATALOG_FORMAT)?;
        }
        Ok(())
    }

    pub fn set_page_reuse(&mut self, enabled: bool) {
        self.reuse_pages = enabled;
        if enabled && self.has_free_pages() {
            match self.page_ownership_conflicts() {
                Ok(conflicts) if conflicts.is_empty() => {}
                result => {
                    self.reuse_pages = false;
                    tracing::warn!(?result, "Reuso de páginas suspenso: confira o catálogo com DBCC CHECKDB");
                }
            }
        }
    }

    pub fn has_free_pages(&self) -> bool {
        self.catalog.tables.values().any(|table| !table.free_pages.is_empty())
    }

    pub fn emptied_pages(&self) -> usize {
        self.emptied_pages
    }

    pub fn empty_page_candidates(&self, tables: &BTreeSet<String>) -> usize {
        if !self.reuse_pages { return 0; }
        tables.iter().filter_map(|key| {
            let empty = self.empty_pages.get(key)?;
            let last = self.catalog.tables.get(key)?.pages.last();
            Some(empty.len() - usize::from(last.is_some_and(|pid| empty.contains(pid))))
        }).sum()
    }

    /// Só depois de trocar o WAL. O catálogo anterior ainda conserva as páginas em caso de falha.
    pub fn collect_free_pages(&mut self, tables: &BTreeSet<String>, cited: &BTreeSet<u64>) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.reuse_pages || !self.is_new_format() || cassql_core::det::is_active() {
            return Ok(());
        }
        let mut changes = Vec::new();
        {
            let mut bp = self.bp.lock().unwrap();
            for key in tables {
                let Some(table) = self.catalog.tables.get(key) else { continue };
                let count = table.pages.len().saturating_sub(1);
                let mut heap = BTreeSet::new();
                for &pid in &table.pages[..count] {
                    if cited.contains(&pid) { continue; }
                    if readable(bp.get(pid))?.is_some_and(|page| page.header.flags == crate::page::PAGE_FLAG_DATA && Self::page_is_empty(&page)) {
                        heap.insert(pid);
                    }
                }
                let lob: BTreeSet<_> = self.freed_lob_pages.get(key).into_iter().flatten()
                    .filter(|pid| !cited.contains(pid)).copied().collect();
                if !heap.is_empty() || !lob.is_empty() {
                    changes.push((key, heap, lob));
                }
            }
        }
        self.release_pages(changes)
    }

    /// Só com o WAL já cortado e sem transação aberta. O resultado depende apenas das páginas e do catálogo gravados.
    pub fn reclaim_pages(&mut self, tables: &BTreeSet<String>) -> CasResult<usize> {
        self.emptied_pages = 0;
        self.ensure_writable()?;
        if !self.is_new_format() {
            return Ok(0);
        }
        let mut changes = Vec::new();
        {
            let mut bp = self.bp.lock().unwrap();
            let (owners, conflicts, complete) = self.page_owners(&mut bp)?;
            if !conflicts.is_empty() {
                tracing::warn!(?conflicts, "Páginas não recolhidas: confira o catálogo com DBCC CHECKDB");
                return Ok(0);
            }
            // Recolher só parte faria um nó do cluster com página ilegível escolher páginas diferentes.
            let unreadable = || CasError::Storage("Páginas não recolhidas: há página ou valor longo ilegível; confira com DBCC CHECKDB".into());
            if !complete {
                return Err(unreadable());
            }
            let mut orphans = BTreeSet::new();
            for pid in (0..bp.num_pages()).filter(|pid| !owners.contains_key(pid)) {
                let page = readable(bp.get(pid))?.ok_or_else(unreadable)?;
                // delete_lob deixa a página liberada como página de dados vazia.
                if page.header.flags == PAGE_FLAG_LOB || (page.header.flags == crate::page::PAGE_FLAG_DATA && Self::page_is_empty(&page)) {
                    orphans.insert(pid);
                }
            }
            for key in tables {
                let Some(table) = self.catalog.tables.get(key) else { continue };
                let mut heap = BTreeSet::new();
                for &pid in &table.pages[..table.pages.len().saturating_sub(1)] {
                    let page = readable(bp.get(pid))?.ok_or_else(unreadable)?;
                    if page.header.flags == crate::page::PAGE_FLAG_DATA && Self::page_is_empty(&page) {
                        heap.insert(pid);
                    }
                }
                let lob = std::mem::take(&mut orphans);
                if !heap.is_empty() || !lob.is_empty() {
                    changes.push((key, heap, lob));
                }
            }
        }
        let reclaimed = changes.iter().map(|(_, heap, lob)| heap.len() + lob.len()).sum();
        self.release_pages(changes)?;
        Ok(reclaimed)
    }

    /// Move para a lista livre de cada tabela e grava o catálogo; se a gravação falhar, desfaz.
    fn release_pages(&mut self, changes: Vec<(&String, BTreeSet<u64>, BTreeSet<u64>)>) -> CasResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut previous = Vec::with_capacity(changes.len());
        for (key, heap, lob) in &changes {
            let table = self.catalog.tables.get_mut(*key).unwrap();
            previous.push((*key, table.pages.clone(), table.free_pages.clone()));
            table.pages.retain(|pid| !heap.contains(pid));
            table.free_pages.extend(heap.iter().chain(lob).copied());
        }
        if let Err(error) = self.save_catalog() {
            for (key, pages, free_pages) in previous {
                let table = self.catalog.tables.get_mut(key).unwrap();
                table.pages = pages;
                table.free_pages = free_pages;
            }
            return Err(error);
        }
        for (key, heap, lob) in changes {
            if let Some(empty) = self.empty_pages.get_mut(key) { empty.retain(|pid| !heap.contains(pid)); }
            if let Some(freed) = self.freed_lob_pages.get_mut(key) { freed.retain(|pid| !lob.contains(pid)); }
        }
        Ok(())
    }

    /// Cada ocorrência tem um dono, inclusive slots de texto longo e páginas livres.
    pub fn page_ownership_conflicts(&self) -> CasResult<Vec<(u64, String, String)>> {
        Ok(self.page_owners(&mut self.bp.lock().unwrap())?.1)
    }

    /// Dono de cada página, donos em conflito e se todas as páginas e cadeias de texto longo puderam ser lidas.
    #[allow(clippy::type_complexity)]
    fn page_owners(&self, bp: &mut BufferPool) -> CasResult<(BTreeMap<u64, String>, Vec<(u64, String, String)>, bool)> {
        let mut owners = BTreeMap::new();
        let mut conflicts = Vec::new();
        let mut complete = true;
        let mut record = |page, owner: String| {
            if let Some(previous) = owners.insert(page, owner.clone()) {
                conflicts.push((page, previous, owner));
            }
        };
        for (key, table) in &self.catalog.tables {
            for &pid in &table.free_pages { record(pid, format!("lista livre de {key}")); }
            for &pid in &table.pages {
                record(pid, key.clone());
                let Some(page) = readable(bp.get(pid))? else { complete = false; continue };
                for (slot, raw, flags) in page.iter_records_with_slots_and_flags() {
                    if flags & SLOT_FLAG_LOB_PTR == 0 { continue; }
                    let Ok(ptr) = LobPointer::from_bytes(&raw) else { complete = false; continue };
                    let mut next = ptr.head_page_id;
                    let mut seen = BTreeSet::new();
                    while next != crate::lob::NO_NEXT_PAGE && seen.insert(next) {
                        record(next, format!("valor longo de {key} ({pid}:{slot})"));
                        let Some((following, _, _)) = readable(bp.get(next))?.and_then(|chunk| LobManager::verify_lob_page(&chunk).ok()) else {
                            complete = false;
                            break;
                        };
                        next = following;
                    }
                }
            }
        }
        Ok((owners, conflicts, complete))
    }

    fn page_is_empty(page: &Page) -> bool {
        !page.has_delete_reservations()
            && page.slots().iter().all(|slot| slot.flags & crate::page::SLOT_FLAG_DELETED != 0)
    }

    pub fn ensure_new_format(&mut self) -> CasResult<()> {
        if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() {
            return Err(CasError::Sql { number: 40510, message: "Recurso não suportado no cluster Raft.".into() });
        }
        self.ensure_writable()?;
        if !self.is_new_format() {
            self.save_catalog_format(cassql_core::version::CATALOG_FORMAT)?;
        }
        Ok(())
    }

    /// Somente após checkpoint e o corte completo do WAL, sem transação aberta.
    pub fn clear_new_format_after_full_cut(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        if self.is_new_format() && !self.raft_sql_v3_enabled() {
            self.save_catalog_format(0)?;
            self.freed_lob_pages.clear();
            self.empty_pages.clear();
        }
        Ok(())
    }

    fn save_indexes(&mut self) -> CasResult<()> {
        let store = IndexStoreRef {
            format: INDEX_KEY_FORMAT,
            indexes: &self.indexes,
        };
        let saved = atomic_write_json(&self.data_dir.join("indexes.json"), &store);
        if saved.is_err() {
            // O arquivo ficou atrás da memória: uma queda antes do próximo checkpoint refaz os índices.
            let _ = self.mark_indexes_dirty();
        }
        saved
    }

    /// PERF: a abertura depois de uma queda acerta os índices um a um, e cada gravação levaria os de todos os bancos.
    fn save_changed_indexes(&mut self) -> CasResult<()> {
        if self.opened_dirty { Ok(()) } else { self.save_indexes() }
    }

    /// PERF: indices em memoria passaram a ficar a frente do arquivo; grava o marcador (com fsync) uma vez por periodo.
    fn mark_indexes_dirty(&mut self) -> CasResult<()> {
        // Marcador já gravado não é recusado: um DELETE interrompido precisa devolver a linha ao índice.
        if self.indexes_dirty {
            return Ok(());
        }
        self.ensure_writable()?;
        let f = std::fs::File::create(self.data_dir.join("indexes.dirty"))?;
        f.sync_all()?;
        self.indexes_dirty = true;
        Ok(())
    }

    /// PERF: o motor registra aqui a entrega do buffer do WAL (protocolo WAL: log antes de pagina de dados).
    /// `log_failed` é o aviso de falha do log, que o gancho e o WAL ligam: a partir dele nada mais é gravado.
    pub fn set_pre_write_hook(&mut self, hook: PreWriteHook, log_failed: Arc<AtomicBool>) {
        self.log_failed = log_failed.clone();
        self.bp.lock().unwrap().set_pre_write_hook(hook, log_failed);
    }

    /// PERF: incrementa a versao da tabela (qualquer mutacao de linhas, criacao ou remocao).
    fn bump(&mut self, table: &str) -> u64 {
        let n = TABLE_VERSION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(version) = self.versions.get_mut(table) {
            std::mem::replace(version, n)
        } else {
            self.versions.insert(table.to_string(), n);
            0
        }
    }

    /// Uma projeção por tabela, reconstruída sob a mesma trava externa que protege o heap.
    /// `None`: tabela ilegível ou linha incompatível. O chamador mantém o erro da leitura antiga.
    pub fn heap_index<I: HeapIndex + Default>(&mut self, table: &str) -> Option<&I> {
        if self.unreadable.contains(table) { return None; }
        let version = self.table_version(table);
        if !self.heap_indexes.get(table).is_some_and(|cached| cached.version == version && (&*cached.index as &dyn Any).is::<I>()) {
            self.heap_indexes.remove(table);
            let mut index = I::default();
            self.for_each_row(table, |rid, raw| {
                let values: Vec<SqlValue> = serde_json::from_slice(raw)?;
                if index.insert(rid, &values) { Ok(()) }
                else { Err(CasError::Storage("Linha incompatível com o índice em memória.".into())) }
            }).ok()?;
            self.heap_indexes.insert(table.into(), CachedHeapIndex { version, index: Box::new(index) });
        }
        self.cached_heap_index(table)
    }

    /// Consulta uma projeção já aberta, sem tomar emprestado o armazenamento para escrita.
    pub fn cached_heap_index<I: HeapIndex>(&self, table: &str) -> Option<&I> {
        let cached = self.heap_indexes.get(table)?;
        if cached.version != self.table_version(table) || self.unreadable.contains(table) { return None; }
        (&*cached.index as &dyn Any).downcast_ref()
    }

    fn change_heap_index(&mut self, table: &str, previous: u64, old: Option<RowId>, new: Option<(RowId, &[u8])>) {
        let version = self.table_version(table);
        let Some(cached) = self.heap_indexes.get_mut(table).filter(|cached| cached.version == previous) else { return };
        if let Some(rid) = old { cached.index.remove(rid); }
        if new.is_none_or(|(rid, raw)| serde_json::from_slice::<Vec<SqlValue>>(raw).is_ok_and(|values| cached.index.insert(rid, &values))) {
            cached.version = version;
        } else {
            self.heap_indexes.remove(table);
        }
    }

    /// PERF: versao atual da tabela (0 se nunca mutada nesta execucao). Muda a cada insert/update/delete/truncate/drop.
    pub fn table_version(&self, table: &str) -> u64 {
        self.versions.get(table).copied().unwrap_or(0)
    }

    /// PERF: percorre as linhas JSON da tabela sem materializar o vetor inteiro de (RowId, bytes) de uma vez
    /// por pagina; o callback recebe cada linha decodificada. Retorna Err se o callback falhar.
    pub fn for_each_row(
        &self,
        table: &str,
        mut f: impl FnMut(RowId, &[u8]) -> CasResult<()>,
    ) -> CasResult<()> {
        let pages = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .clone();
        let mut bp = self.bp.lock().unwrap();
        for pid in pages {
            let page = bp.get(pid).map_err(|e| Self::unreadable_table(table, e))?;
            for (slot_id, raw, flags) in page.iter_records_with_slots_and_flags() {
                let row = Self::decode_payload(&mut bp, raw, flags).map_err(|e| Self::unreadable_table(table, e))?;
                f(RowId::new(pid, slot_id), &row)?;
            }
        }
        Ok(())
    }

    pub fn scan_table_page(&self, table: &str, page: u64) -> CasResult<Vec<(RowId, Vec<u8>)>> {
        let mut bp = self.bp.lock().unwrap();
        let image = bp.get(page).map_err(|error| Self::unreadable_table(table, error))?;
        image.iter_records_with_slots_and_flags().into_iter().map(|(slot, raw, flags)| {
            let value = Self::decode_payload(&mut bp, raw, flags).map_err(|error| Self::unreadable_table(table, error))?;
            Ok((RowId::new(page, slot), value))
        }).collect()
    }

    /// PERF: grava a lista de paginas das tabelas se cresceu desde a ultima gravacao (no maximo 1 fsync por commit).
    pub fn commit_catalog(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        if self.catalog_dirty {
            self.save_catalog()?;
            self.catalog_dirty = false;
        }
        Ok(())
    }

    /// PERF: ponto de durabilidade barato para o commit: grava paginas sujas (um fsync, nada se estiver limpo)
    /// e o catalogo de paginas se mudou. Nao grava indices (o marcador `indexes.dirty` cobre a queda).
    pub fn commit_flush(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        self.bp.lock().unwrap().flush()?;
        if self.catalog_dirty {
            self.save_catalog()?;
            self.catalog_dirty = false;
        }
        Ok(())
    }

    pub fn create_table(&mut self, def: TableDef) -> CasResult<()> {
        let name = def.name.clone();
        self.add_table(def)?;
        // Recusada, ela não fica: o catálogo não a conhece, e a página vazia não é de ninguém.
        self.save_catalog().inspect_err(|_| { self.catalog.tables.remove(&name); })
    }

    /// Para desfazer um DROP: sem poder gravar, a tabela fica na memória e o catálogo, pendente.
    pub fn restore_table(&mut self, def: TableDef) -> CasResult<()> {
        self.add_table(def)?;
        if let Err(error) = self.save_catalog() {
            tracing::warn!(%error, "Catálogo pendente depois de desfazer um DROP TABLE");
        }
        Ok(())
    }

    fn add_table(&mut self, def: TableDef) -> CasResult<()> {
        self.ensure_writable()?;
        if self.catalog.tables.contains_key(&def.name) {
            return Err(CasError::Invalid("table exists".into()));
        }
        let pid = {
            let mut bp = self.bp.lock().unwrap();
            let pid = bp.allocate_page()?;
            let page = Page::new(pid);
            bp.put(page, true)?;
            bp.flush()?;
            pid
        };
        self.catalog.tables.insert(
            def.name.clone(),
            TableMeta {
                columns: def.columns.iter().map(ColumnDefSer::from).collect(),
                pages: vec![pid],
                free_pages: BTreeSet::new(),
            },
        );
        self.bump(&def.name);
        Ok(())
    }

    pub fn drop_table(&mut self, name: &str) -> CasResult<()> {
        self.ensure_writable()?;
        let Some(meta) = self.catalog.tables.remove(name) else {
            return Err(CasError::NotFound(name.into()));
        };
        self.catalog_dirty = true;
        self.freed_lob_pages.remove(name);
        self.empty_pages.remove(name);
        self.heap_indexes.remove(name);
        self.bump(name);
        self.unreadable.remove(name);
        self.importing.remove(name);
        let cleared = (|| {
            let mut bp = self.bp.lock().unwrap();
            for pid in meta.pages {
                if let Some(page) = readable(bp.get(pid))? {
                    for (_, raw, flags) in page.iter_records_with_slots_and_flags() {
                        if flags & SLOT_FLAG_LOB_PTR != 0 {
                            if let Ok(ptr) = LobPointer::from_bytes(&raw) {
                                LobManager::delete_lob(&mut bp, ptr)?;
                            }
                        }
                    }
                }
                bp.put(Page::new(pid), true)?;
            }
            bp.flush()
        })();
        // O log falhou no meio: índices e catálogo ficam como estão no disco.
        if self.suspended() {
            return cleared;
        }
        let to_remove: Vec<String> = self
            .indexes
            .iter()
            .filter(|(_, idx)| idx.meta.table == name)
            .map(|(k, _)| k.clone())
            .collect();
        if !to_remove.is_empty() {
            for idx_name in to_remove {
                self.indexes.remove(&idx_name);
            }
            // PERF: o próximo checkpoint grava o arquivo. Apagar um banco o regravaria, com os índices de todos, a cada tabela.
            self.mark_indexes_dirty()?;
        }
        self.save_catalog()?;
        cleared
    }

    pub fn table_columns(&self, name: &str) -> CasResult<Vec<ColumnDef>> {
        let m = self
            .catalog
            .tables
            .get(name)
            .ok_or_else(|| CasError::NotFound(name.into()))?;
        Ok(m.columns.iter().cloned().map(ColumnDef::from).collect())
    }

    pub fn replace_table_columns(&mut self, name: &str, columns: Vec<ColumnDef>) -> CasResult<()> {
        self.ensure_writable()?;
        let table = self.catalog.tables.get_mut(name).ok_or_else(|| CasError::NotFound(name.into()))?;
        table.columns = columns.iter().map(ColumnDefSer::from).collect();
        self.catalog_dirty = true;
        Ok(())
    }

    pub fn table_pages(&self, name: &str) -> CasResult<Vec<u64>> {
        let m = self
            .catalog
            .tables
            .get(name)
            .ok_or_else(|| CasError::NotFound(name.into()))?;
        Ok(m.pages.clone())
    }

    pub fn table_has_rows(&self, name: &str) -> CasResult<bool> {
        let table = self.catalog.tables.get(name).ok_or_else(|| CasError::NotFound(name.into()))?;
        let mut bp = self.bp.lock().unwrap();
        for &page in &table.pages {
            if bp.get(page)?.slots().iter().any(|slot| !slot.is_deleted()) { return Ok(true); }
        }
        Ok(false)
    }

    pub fn has_table(&self, name: &str) -> bool {
        self.catalog.tables.contains_key(name)
    }

    pub fn list_tables(&self) -> Vec<String> {
        self.catalog.tables.keys().cloned().collect()
    }

    fn encode_payload(bp: &mut BufferPool, row: &[u8]) -> CasResult<(Vec<u8>, u16)> {
        Self::encode_payload_reusing(bp, row, &mut BTreeSet::new())
    }

    fn encode_payload_reusing(bp: &mut BufferPool, row: &[u8], free: &mut BTreeSet<u64>) -> CasResult<(Vec<u8>, u16)> {
        if row.len() > MAX_INLINE_RECORD_SIZE {
            let ptr = LobManager::write_lob_reusing(bp, row, free)?;
            Ok((ptr.to_bytes().to_vec(), SLOT_FLAG_LOB_PTR))
        } else {
            Ok((row.to_vec(), 0))
        }
    }

    fn decode_payload(bp: &mut BufferPool, raw: Vec<u8>, flags: u16) -> CasResult<Vec<u8>> {
        if flags & SLOT_FLAG_LOB_PTR != 0 {
            let ptr = LobPointer::from_bytes(&raw)?;
            LobManager::read_lob(bp, ptr)
        } else {
            Ok(raw)
        }
    }

    /// Insere e torna a linha duravel imediatamente (flush + fsync). Para cargas use `insert_row_returning_id`
    /// seguido de um unico `commit_flush()`.
    pub fn insert_row(&mut self, table: &str, row: Vec<u8>) -> CasResult<()> {
        let _ = self.insert_row_returning_id(table, row)?;
        self.commit_flush()
    }

    /// PERF: nao faz flush/fsync nem grava o catalogo por linha (durabilidade em `commit_flush()`/`checkpoint()`).
    /// Insere na ultima pagina da tabela (sem varrer/clonar as demais); se nao couber, aloca pagina nova.
    /// ponytail: espaco liberado por DELETE em paginas antigas nao e reaproveitado por INSERT (so por TRUNCATE);
    /// adicionar mapa de espaco livre se tabelas com muita rotatividade crescerem demais.
    pub fn insert_row_returning_id(&mut self, table: &str, row: Vec<u8>) -> CasResult<RowId> {
        self.ensure_writable()?;
        let previous = self.bump(table);
        let meta = self
            .catalog
            .tables
            .get_mut(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?;
        let last = meta.pages.last().copied();
        let mut no_reuse = BTreeSet::new();
        let free = if (self.reuse_pages && !cassql_core::det::is_active()) || cassql_core::det::is_raft_sql_v2() { &mut meta.free_pages } else { &mut no_reuse };

        let before = free.len();
        let inserted = (|| -> CasResult<_> {
            let mut bp = self.bp.lock().unwrap();
            let (payload, flags) = Self::encode_payload_reusing(&mut bp, &row, free)?;
            let mut placed = None;
            if let Some(pid) = last {
                if let Some(slot) = bp.insert_record_in_page(pid, &payload, flags)? {
                    placed = Some(RowId::new(pid, slot));
                }
            }
            Ok(match placed {
                Some(r) => (r, false),
                None => {
                    let pid = bp.allocate_page_reusing(free)?;
                    let mut page = Page::new(pid);
                    let slot_id = page.insert_record_with_flags(&payload, flags).ok_or_else(|| {
                        CasError::Storage("failed to insert record into newly allocated page".into())
                    })?;
                    bp.put(page, true)?;
                    (RowId::new(pid, slot_id), true)
                }
            })
        })();
        self.catalog_dirty |= free.len() != before;
        let (rid, new_page) = inserted?;

        if new_page {
            meta.pages.push(rid.page_id);
            // PERF: lista de paginas adiada: gravada 1x por commit (`commit_catalog`, antes do registro Commit do WAL),
            // pois o redo enderea linhas por (pagina, slot) e a pagina precisa estar listada apos uma queda.
            self.catalog_dirty = true;
        }
        if let Some(empty) = self.empty_pages.get_mut(table) { empty.remove(&rid.page_id); }
        self.change_heap_index(table, previous, None, Some((rid, &row)));
        Ok(rid)
    }

    /// BAK: bulk insert for RESTORE: fills the last page first, flushes and saves the catalog once at the end
    /// (`insert_row` flushes + fsyncs every row and scans every page). Does not maintain indexes (same as `insert_row`).
    pub fn insert_rows_bulk(&mut self, table: &str, rows: Vec<Vec<u8>>) -> CasResult<()> {
        self.insert_rows_append(table, rows)?;
        self.commit_catalog()
    }

    /// ATTACH: carga em fluxo de tabelas de qualquer tamanho. Custo O(lote): nao clona paginas nem a lista de
    /// paginas e nao regrava o catalogo (fica `catalog_dirty`; o chamador grava com `checkpoint()` por tabela).
    pub fn insert_rows_append(&mut self, table: &str, rows: Vec<Vec<u8>>) -> CasResult<()> {
        self.ensure_writable()?;
        if rows.is_empty() {
            return Ok(());
        }
        self.bump(table);
        let mut last = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .last()
            .copied();
        let mut new_pages = Vec::new();
        {
            let mut bp = self.bp.lock().unwrap();
            for row in &rows {
                let (payload, flags) = Self::encode_payload(&mut bp, row)?;
                if let Some(pid) = last {
                    if bp.insert_record_in_page(pid, &payload, flags)?.is_some() {
                        continue;
                    }
                }
                let pid = bp.allocate_page()?;
                let mut page = Page::new(pid);
                page.insert_record_with_flags(&payload, flags).ok_or_else(|| {
                    CasError::Storage("failed to insert record into newly allocated page".into())
                })?;
                bp.put(page, true)?;
                new_pages.push(pid);
                last = Some(pid);
            }
            bp.flush()?;
        }
        if !new_pages.is_empty() {
            self.catalog.tables.get_mut(table).unwrap().pages.extend(new_pages);
            self.catalog_dirty = true;
        }
        Ok(())
    }

    pub fn scan_rows(&self, table: &str) -> CasResult<Vec<Vec<u8>>> {
        Ok(self
            .scan_rows_with_ids(table)?
            .into_iter()
            .map(|(_, row)| row)
            .collect())
    }

    pub fn scan_rows_with_ids(&self, table: &str) -> CasResult<Vec<(RowId, Vec<u8>)>> {
        let pages = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .clone();
        let mut out = Vec::new();
        let mut bp = self.bp.lock().unwrap();
        for pid in pages {
            let page = bp.get(pid).map_err(|e| Self::unreadable_table(table, e))?;
            for (slot_id, raw, flags) in page.iter_records_with_slots_and_flags() {
                let row = Self::decode_payload(&mut bp, raw, flags).map_err(|e| Self::unreadable_table(table, e))?;
                out.push((RowId::new(pid, slot_id), row));
            }
        }
        Ok(out)
    }

    fn unreadable_table(table: &str, error: CasError) -> CasError {
        CasError::Storage(format!("A tabela '{table}' tem dados ilegíveis no disco e precisa ser restaurada de um backup: {error}"))
    }

    /// Como `scan_rows_with_ids`, sem as linhas e páginas ilegíveis, e se não havia nenhuma: antes da recuperação, uma linha não
    /// confirmada pode apontar para páginas LOB que não chegaram ao disco.
    #[allow(clippy::type_complexity)]
    pub fn scan_readable_rows(&self, table: &str) -> CasResult<(Vec<(RowId, Vec<u8>)>, bool)> {
        let (mut out, mut complete) = (Vec::new(), true);
        let pages = self.table_pages(table)?;
        let mut bp = self.bp.lock().unwrap();
        for pid in pages {
            let Some(page) = readable(bp.get(pid))? else {
                complete = false;
                continue;
            };
            for (slot_id, raw, flags) in page.iter_records_with_slots_and_flags() {
                match readable(Self::decode_payload(&mut bp, raw, flags))? {
                    Some(row) => out.push((RowId::new(pid, slot_id), row)),
                    None => complete = false,
                }
            }
        }
        Ok((out, complete))
    }

    /// Antes de recuperar: página citada que não chegou ao arquivo passa a existir, ilegível. Sem isto ela seria lida como vazia,
    /// ou o número dela iria para outra tabela.
    pub fn reserve_pages(&mut self, cited: u64) -> CasResult<()> {
        let listed = self.catalog.tables.values().flat_map(|t| t.pages.iter().chain(&t.free_pages)).map(|pid| pid + 1).max().unwrap_or(0);
        self.bp.lock().unwrap().extend(cited.max(listed))
    }

    pub fn unreadable_pages(&self) -> CasResult<BTreeSet<u64>> {
        let bp = self.bp.lock().unwrap();
        let mut out = BTreeSet::new();
        for pid in 0..bp.num_pages() {
            if !bp.read_page_raw_for_verify(pid)?.verify_checksum() {
                out.insert(pid);
            }
        }
        Ok(out)
    }

    /// Esvazia a página: tudo que ela tinha está no WAL.
    pub fn clear_page(&mut self, pid: u64) -> CasResult<()> {
        self.heap_indexes.clear();
        self.bp.lock().unwrap().put(Page::new(pid), true)
    }

    /// Destino das páginas que ficaram ilegíveis depois da recuperação: a que uma linha usa fica como está, para a leitura dar erro,
    /// e volta com a tabela dela. As demais viram vazias, menos se alguma tabela ficou ilegível: podem ser o resto de uma linha dela,
    /// que a página perdida não deixa alcançar.
    pub fn settle_unreadable_pages(&mut self, mut pages: BTreeSet<u64>) -> CasResult<Vec<(String, u64)>> {
        let mut out = Vec::new();
        if pages.is_empty() {
            return Ok(out);
        }
        self.heap_indexes.clear();
        let mut bp = self.bp.lock().unwrap();
        for (table, pid) in self.catalog.tables.iter().flat_map(|(name, t)| t.pages.iter().map(move |pid| (name, *pid))) {
            if pages.remove(&pid) {
                out.push((table.clone(), pid));
                continue;
            }
            let Some(page) = readable(bp.get(pid))? else { continue };
            for (_, raw, _) in page.iter_records_with_slots_and_flags().into_iter().filter(|(_, _, flags)| flags & SLOT_FLAG_LOB_PTR != 0) {
                let Ok(ptr) = LobPointer::from_bytes(&raw) else {
                    out.push((table.clone(), pid));
                    continue;
                };
                let (mut next, mut visited) = (ptr.head_page_id, BTreeSet::new());
                while !pages.contains(&next) {
                    if !visited.insert(next) {
                        out.push((table.clone(), next));
                        break;
                    }
                    let Some((following, _, _)) = readable(bp.get(next))?.and_then(|page| LobManager::verify_lob_page(&page).ok()) else { break };
                    next = following;
                }
                if pages.remove(&next) {
                    out.push((table.clone(), next));
                }
            }
        }
        if out.is_empty() {
            for pid in pages {
                bp.put(Page::new(pid), true)?;
            }
        }
        Ok(out)
    }

    pub fn get_row(&self, rid: RowId) -> CasResult<Option<Vec<u8>>> {
        let mut bp = self.bp.lock().unwrap();
        if rid.page_id >= bp.num_pages() {
            return Ok(None);
        }
        let page = bp.get(rid.page_id)?;
        let Some((raw, flags)) = page.read_record_with_flags(rid.slot_id) else {
            return Ok(None);
        };
        let row = Self::decode_payload(&mut bp, raw, flags)?;
        Ok(Some(row))
    }

    /// Deixa as linhas citadas no WAL como `rows` manda (`None`: ausente), qualquer que seja a versão da página no disco, e as
    /// demais como estão. Os slots não mudam. Devolve os das linhas que não couberam. Só na recuperação: nenhuma reserva vale.
    /// As páginas LOB da versão anterior não são liberadas: o ponteiro pode citar páginas perdidas que já são de outra linha.
    /// ponytail: elas ficam sem uso; varrê-las se o arquivo crescer.
    pub fn restore_wal_page(&mut self, table: &str, pid: u64, rows: &BTreeMap<u16, Option<&[u8]>>) -> CasResult<Vec<u16>> {
        self.ensure_writable()?;
        self.bump(table);
        let mut left_out = Vec::new();
        let mut bp = self.bp.lock().unwrap();
        while pid >= bp.num_pages() {
            bp.allocate_page()?;
        }
        // A imagem antiga de uma página livre pode ser uma cadeia LOB sem dono depois da queda.
        let was_free = self.catalog.tables.values().any(|table| table.free_pages.contains(&pid));
        let old = if was_free { Page::new(pid) } else { bp.get(pid)? };
        if old.header.flags == PAGE_FLAG_LOB
            || (old.has_delete_reservations() && !self.delete_reservations.is_empty())
            || self.catalog.tables.iter().any(|(name, t)| name != table && t.pages.contains(&pid))
        {
            return Err(CasError::Storage(format!("Página {pid} incompatível com a tabela do WAL")));
        }
        let last = rows.iter().filter(|(_, row)| row.is_some()).map(|(slot, _)| slot + 1).max().unwrap_or(0);
        let num_slots = old.header.num_slots.max(last);
        let current: Vec<_> = (0..num_slots).map(|slot| old.read_record_with_flags(slot)).collect();
        let stored = |row: &[u8]| if row.len() > MAX_INLINE_RECORD_SIZE { LobPointer::ENCODED_SIZE } else { row.len() };
        // As linhas de fora do WAL têm o espaço garantido.
        let mut used = PAGE_HEADER_SIZE + num_slots as usize * SLOT_SIZE
            + current.iter().zip(0..).filter(|(_, slot)| !rows.contains_key(slot)).flat_map(|(row, _)| row).map(|(raw, _)| raw.len()).sum::<usize>();
        let mut page = Page::new(pid);
        for (slot, now) in (0..num_slots).zip(current) {
            let wanted = match rows.get(&slot) {
                None => now,
                Some(row) => {
                    let mut row = *row;
                    if let Some(image) = row {
                        if used + stored(image) > PAGE_SIZE {
                            left_out.push(slot);
                            row = None;
                        } else {
                            used += stored(image);
                        }
                    }
                    let same = match (&now, row) {
                        (Some((raw, flags)), Some(image)) => Self::decode_payload(&mut bp, raw.clone(), *flags).is_ok_and(|now| now == image),
                        _ => false,
                    };
                    if same {
                        now
                    } else {
                        row.map(|image| Self::encode_payload(&mut bp, image)).transpose()?
                    }
                }
            };
            let (data, flags) = wanted.as_ref().map_or((&[][..], 0), |(data, flags)| (data.as_slice(), *flags));
            if page.insert_record_with_flags(data, flags) != Some(slot) {
                return Err(CasError::Storage(format!("Sem espaço para restaurar a página {pid}")));
            }
            if wanted.is_none() {
                page.delete_record(slot);
            }
        }
        bp.put(page, true)?;
        drop(bp);
        self.list_page(table, pid)?;
        Ok(left_out)
    }

    pub fn list_page(&mut self, table: &str, pid: u64) -> CasResult<()> {
        for meta in self.catalog.tables.values_mut() {
            self.catalog_dirty |= meta.free_pages.remove(&pid);
        }
        let meta = self.catalog.tables.get_mut(table).ok_or_else(|| CasError::NotFound(table.into()))?;
        if !meta.pages.contains(&pid) {
            meta.pages.push(pid);
            self.catalog_dirty = true;
            self.bump(table);
        }
        Ok(())
    }

    /// As versões LOB substituídas desde a última chamada são de `txn`. Chamar antes de soltar o catálogo.
    pub fn keep_replaced_lobs(&mut self, txn: TxnId) {
        if !self.replaced_lobs.is_empty() {
            self.txn_lobs.entry(txn).or_default().append(&mut self.replaced_lobs);
        }
    }

    /// Libera as versões LOB que `txn` substituiu. Só depois do registro Commit ou Abort: até ali a queda precisa delas.
    pub fn free_replaced_lobs(&mut self, txn: TxnId) {
        let recycle = self.reuse_pages && self.is_new_format();
        let mut bp = self.bp.lock().unwrap();
        for (table, ptr) in self.txn_lobs.remove(&txn).unwrap_or_default() {
            match LobManager::delete_lob(&mut bp, ptr) {
                Ok(freed) => {
                    self.emptied_pages += freed.len();
                    if recycle { self.freed_lob_pages.entry(table).or_default().extend(freed); }
                }
                Err(error) => tracing::warn!(%error, %table, "Falha ao liberar páginas de valor longo"),
            }
        }
    }

    pub fn update_row(&mut self, table: &str, rid: RowId, new_row: Vec<u8>) -> CasResult<RowId> {
        self.ensure_writable()?;
        let previous = self.bump(table);
        let recycle = self.reuse_pages && self.is_new_format();
        let meta = self
            .catalog
            .tables
            .get_mut(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?;
        let pages = &meta.pages;
        let mut no_reuse = BTreeSet::new();
        let free = if (recycle && !cassql_core::det::is_active()) || cassql_core::det::is_raft_sql_v2() { &mut meta.free_pages } else { &mut no_reuse };
        let before = free.len();

        let updated = (|| -> CasResult<_> {
            let mut bp = self.bp.lock().unwrap();
            if rid.page_id >= bp.num_pages() {
                return Err(CasError::NotFound(format!("row {:?}", rid)));
            }
            let mut page = bp.get(rid.page_id)?;
            let Some((old_raw, old_flags)) = page.read_record_with_flags(rid.slot_id) else {
                return Err(CasError::NotFound(format!("row {:?}", rid)));
            };
            let old_lob = if old_flags & SLOT_FLAG_LOB_PTR != 0 {
                Some(LobPointer::from_bytes(&old_raw)?)
            } else {
                None
            };
            let (new_payload, new_flags) = Self::encode_payload_reusing(&mut bp, &new_row, free)?;
            let result = if page.update_record_with_flags(rid.slot_id, &new_payload, new_flags) {
                bp.put(page, true)?;
                (rid, false)
            } else {
                // A origem permanece intacta e residente até a inserção no destino.
                bp.get(rid.page_id)?;
                bp.pin(rid.page_id);
                let destination = (|| -> CasResult<_> {
                    for &pid in pages {
                        if pid != rid.page_id {
                            if let Some(slot) = bp.insert_record_in_page(pid, &new_payload, new_flags)? {
                                return Ok((RowId::new(pid, slot), false));
                            }
                        }
                    }
                    let pid = bp.allocate_page_reusing(free)?;
                    let mut target = Page::new(pid);
                    let slot = target.insert_record_with_flags(&new_payload, new_flags)
                        .ok_or_else(|| CasError::Storage("failed to insert relocated row".into()))?;
                    bp.put(target, true)?;
                    Ok((RowId::new(pid, slot), true))
                })();
                bp.unpin(rid.page_id);
                let destination = destination?;
                page.delete_record(rid.slot_id);
                let empty = Self::page_is_empty(&page);
                bp.put(page, true)?;
                if recycle && empty { self.empty_pages.entry(table.to_owned()).or_default().insert(rid.page_id); }
                destination
            };
            self.replaced_lobs.extend(old_lob.map(|ptr| (table.to_owned(), ptr)));
            Ok(result)
        })();
        self.catalog_dirty |= free.len() != before;
        let (new_rid, new_page) = updated?;
        if new_page {
            meta.pages.push(new_rid.page_id);
            self.catalog_dirty = true;
        }
        if let Some(empty) = self.empty_pages.get_mut(table) { empty.remove(&new_rid.page_id); }
        self.change_heap_index(table, previous, Some(rid), Some((new_rid, &new_row)));
        Ok(new_rid)
    }

    pub fn delete_row(&mut self, table: &str, rid: RowId) -> CasResult<bool> {
        self.ensure_writable()?;
        if !self.catalog.tables.contains_key(table) {
            return Err(CasError::NotFound(table.into()));
        }
        let previous = self.bump(table);
        let mut bp = self.bp.lock().unwrap();
        if rid.page_id >= bp.num_pages() {
            return Ok(false);
        }
        let mut page = bp.get(rid.page_id)?;
        let Some((raw, flags)) = page.read_record_with_flags(rid.slot_id) else {
            return Ok(false);
        };
        let lob_ptr = if flags & SLOT_FLAG_LOB_PTR != 0 {
            Some(LobPointer::from_bytes(&raw)?)
        } else {
            None
        };
        let deleted = page.delete_record(rid.slot_id);
        if deleted {
            let empty = self.reuse_pages && self.is_new_format() && Self::page_is_empty(&page);
            bp.put(page, true)?;
            drop(bp);
            if empty { self.empty_pages.entry(table.to_owned()).or_default().insert(rid.page_id); }
            self.replaced_lobs.extend(lob_ptr.map(|ptr| (table.to_owned(), ptr)));
            self.change_heap_index(table, previous, Some(rid), None);
        }
        Ok(deleted)
    }

    pub fn reserve_raft_delete(&mut self, txn: TxnId, table: &str, rid: RowId) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.catalog.tables.get(table).is_some_and(|meta| meta.pages.contains(&rid.page_id)) {
            return Err(CasError::Storage(format!("Página fora da tabela no DELETE Raft: {rid:?}")));
        }
        self.bump(table);
        let mut bp = self.bp.lock().unwrap();
        let mut page = bp.get(rid.page_id)?;
        if !page.reserve_delete(rid.slot_id) {
            return Err(CasError::Storage(format!("Slot indisponível no DELETE Raft: {rid:?}")));
        }
        // Não liberar LOB: o ponteiro faz parte da imagem reservada.
        bp.put(page, true)?;
        drop(bp);
        self.delete_reservations.entry(txn).or_default().insert(rid);
        Ok(())
    }

    pub fn restore_raft_delete(&mut self, txn: TxnId, table: &str, rid: RowId, before: &[u8]) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.delete_reservations.get(&txn).is_some_and(|rows| rows.contains(&rid)) {
            return Err(Self::missing_delete_reservation(rid));
        }
        self.bump(table);
        let mut bp = self.bp.lock().unwrap();
        let mut page = bp.get(rid.page_id)?;
        let (payload, flags) = page.read_reserved_delete(rid.slot_id)
            .ok_or_else(|| Self::missing_delete_reservation(rid))?;
        if Self::decode_payload(&mut bp, payload, flags)? != before || !page.finish_reserved_delete(rid.slot_id, true) {
            return Err(CasError::Storage(format!("Imagem divergente no undo de DELETE Raft: {rid:?}")));
        }
        bp.put(page, true)?;
        drop(bp);
        let rows = self.delete_reservations.get_mut(&txn).unwrap();
        rows.remove(&rid);
        if rows.is_empty() { self.delete_reservations.remove(&txn); }
        Ok(())
    }

    /// Chamado somente após o commit definitivo no WAL. Uma falha impede aplicar novas entradas.
    pub fn commit_raft_deletes(&mut self, txn: TxnId) -> CasResult<()> {
        self.ensure_writable()?;
        let Some(rows) = self.delete_reservations.get(&txn) else { return Ok(()); };
        let mut bp = self.bp.lock().unwrap();
        let mut rows = rows.iter().peekable();
        while let Some(rid) = rows.peek().copied() {
            let mut page = bp.get(rid.page_id)?;
            let mut lobs = Vec::new();
            // Todos os slots desta página são liberados juntos, sem alterar seus RowIds.
            while let Some(rid) = rows.next_if(|next| next.page_id == page.header.page_id) {
                let (payload, flags) = page.read_reserved_delete(rid.slot_id)
                    .ok_or_else(|| Self::missing_delete_reservation(*rid))?;
                if !page.finish_reserved_delete(rid.slot_id, false) {
                    return Err(Self::missing_delete_reservation(*rid));
                }
                if flags & SLOT_FLAG_LOB_PTR != 0 {
                    let ptr = LobPointer::from_bytes(&payload)?;
                    // Valida toda a cadeia antes de liberar: delete_lob tolera links inválidos.
                    LobManager::read_lob(&mut bp, ptr)?;
                    lobs.push(ptr);
                }
            }
            page.compact();
            self.emptied_pages += usize::from(Self::page_is_empty(&page));
            bp.put(page, true)?;
            for ptr in lobs {
                self.emptied_pages += LobManager::delete_lob(&mut bp, ptr)?.len();
            }
        }
        drop(bp);
        self.delete_reservations.remove(&txn);
        Ok(())
    }

    pub fn has_raft_delete_reservations(&self) -> bool {
        !self.delete_reservations.is_empty()
    }

    fn missing_delete_reservation(rid: RowId) -> CasError {
        CasError::Storage(format!("Reserva ausente no DELETE Raft: {rid:?}"))
    }

    pub fn truncate_table(&mut self, table: &str) -> CasResult<()> {
        self.ensure_writable()?;
        let old_pages = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .clone();
        self.bump(table);

        let first_pid = {
            let mut bp = self.bp.lock().unwrap();
            for &pid in &old_pages {
                if let Ok(page) = bp.get(pid) {
                    for (_, raw, flags) in page.iter_records_with_slots_and_flags() {
                        if flags & SLOT_FLAG_LOB_PTR != 0 {
                            if let Ok(ptr) = LobPointer::from_bytes(&raw) {
                                let _ = LobManager::delete_lob(&mut bp, ptr);
                            }
                        }
                    }
                }
                bp.put(Page::new(pid), true)?;
            }
            let keep = if let Some(&first) = old_pages.first() {
                first
            } else {
                let pid = bp.allocate_page()?;
                bp.put(Page::new(pid), true)?;
                pid
            };
            bp.flush()?;
            keep
        };

        self.catalog_dirty = true;
        if let Some(meta) = self.catalog.tables.get_mut(table) {
            meta.pages = vec![first_pid];
        }
        let mut cleared_any_index = false;
        for idx in self.indexes.values_mut() {
            if idx.meta.table == table {
                idx.clear();
                cleared_any_index = true;
            }
        }
        if cleared_any_index {
            self.save_indexes()?;
        }
        self.save_catalog()
    }

    pub fn create_index(&mut self, meta: IndexMeta) -> CasResult<()> {
        self.add_index(meta)?;
        self.save_changed_indexes()
    }

    /// Como `create_index`, sem regravar o `indexes.json`, que tem os índices de todos os bancos: quem importa preenche o índice com
    /// `restore_index_row` e chama `checkpoint()` no fim. O checkpoint de outra sessão no meio não tira o marcador.
    pub fn create_index_for_import(&mut self, meta: IndexMeta) -> CasResult<()> {
        let table = meta.table.clone();
        self.add_index(meta)?;
        self.importing.insert(table);
        Ok(())
    }

    /// Se os índices das tabelas em importação já têm todas as linhas. A tabela completa sai da lista.
    fn imports_filled(&mut self) -> bool {
        while let Some(table) = self.importing.first() {
            if !self.indexes_filled(table).unwrap_or(false) { return false; }
            self.importing.pop_first();
        }
        true
    }

    /// PERF: para na primeira linha a mais que as do índice; só a tabela completa é lida até o fim.
    fn indexes_filled(&self, table: &str) -> CasResult<bool> {
        let sizes: BTreeSet<usize> = self.indexes.values().filter(|i| i.meta.table == table).map(BTreeIndex::len).collect();
        let Some(&size) = sizes.first() else { return Ok(true) };
        let mut rows = 0;
        for page in self.table_pages(table)? {
            rows += self.bp.lock().unwrap().get(page)?.slots().iter().filter(|slot| !slot.is_deleted()).count();
            if rows > size { return Ok(false); }
        }
        Ok(sizes.len() == 1 && rows == size)
    }

    fn add_index(&mut self, meta: IndexMeta) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.catalog.tables.contains_key(&meta.table) {
            return Err(CasError::NotFound(meta.table.clone()));
        }
        if self.indexes.contains_key(&meta.name) {
            return Err(CasError::Invalid(format!(
                "index '{}' already exists",
                meta.name
            )));
        }
        // O índice é gravado vazio e preenchido depois: sem o marcador, uma queda no meio o deixaria valendo sem as linhas.
        self.mark_indexes_dirty()?;
        let name = meta.name.clone();
        self.indexes.insert(name, BTreeIndex::new(meta));
        Ok(())
    }

    pub fn drop_index(&mut self, name: &str) -> CasResult<()> {
        self.ensure_writable()?;
        if self.indexes.remove(name).is_none() {
            return Err(CasError::NotFound(name.into()));
        }
        self.save_changed_indexes()
    }

    /// Como `drop_index`, mas sem poder gravar o índice continua valendo.
    pub fn drop_index_or_keep(&mut self, name: &str) -> CasResult<()> {
        self.ensure_writable()?;
        let Some(index) = self.indexes.remove(name) else {
            return Err(CasError::NotFound(name.into()));
        };
        self.save_changed_indexes().inspect_err(|_| { self.indexes.insert(name.to_string(), index); })
    }

    pub fn get_index(&self, name: &str) -> Option<&BTreeIndex> {
        self.indexes.get(name)
    }

    pub fn list_indexes(&self) -> Vec<IndexMeta> {
        self.indexes.values().map(|i| i.meta.clone()).collect()
    }

    pub fn list_table_indexes(&self, table: &str) -> Vec<IndexMeta> {
        self.indexes
            .values()
            .filter(|i| i.meta.table == table)
            .map(|i| i.meta.clone())
            .collect()
    }

    fn ensure_complete(&self, index: &IndexMeta) -> CasResult<()> {
        if self.unreadable.contains(&index.table) {
            return Err(Self::unreadable_table(&index.table, CasError::Storage(format!("índice '{}' incompleto", index.name))));
        }
        Ok(())
    }

    pub fn index_seek(&self, index_name: &str, key: &[SqlValue]) -> CasResult<Vec<RowId>> {
        let idx = self
            .indexes
            .get(index_name)
            .ok_or_else(|| CasError::NotFound(index_name.into()))?;
        self.ensure_complete(&idx.meta)?;
        Ok(idx.seek_eq(key))
    }

    /// Linhas em que a coluna do índice pode ser igual ao texto `value`; quem chama aplica o `=`. `None`: não coube na memória.
    /// Montado das linhas, e não do índice, que pode vir errado de versão anterior.
    pub fn index_text_rows(&mut self, index_name: &str, value: &SqlValue) -> CasResult<Option<Vec<RowId>>> {
        let idx = self.indexes.get(index_name).ok_or_else(|| CasError::NotFound(index_name.into()))?;
        self.ensure_complete(&idx.meta)?;
        if idx.text_rows.is_none() {
            if !TextRows::fits(idx.len().max(idx.text_need)) {
                return Ok(None);
            }
            let (mut rows, mut fits, mut total) = (TextRows::default(), true, 0);
            self.for_each_row(&idx.meta.table, |rid, raw| {
                total += 1;
                if fits {
                    let values: Vec<SqlValue> = serde_json::from_slice(raw).unwrap_or_default();
                    fits = rows.insert(&Self::extract_index_key(&idx.meta, &values)[0], rid);
                }
                Ok(())
            })?;
            let idx = self.indexes.get_mut(index_name).unwrap();
            if !fits {
                idx.text_need = total;
                return Ok(None);
            }
            idx.text_rows = Some(rows);
        }
        Ok(self.indexes[index_name].text_rows.as_ref().map(|rows| rows.candidates(value)))
    }

    pub fn forget_text_rows(&mut self, table: &str) {
        self.indexes.values_mut().filter(|idx| idx.meta.table == table).for_each(|idx| idx.text_rows = None);
    }

    pub fn index_range_scan(
        &self,
        index_name: &str,
        min: Option<&[SqlValue]>,
        max: Option<&[SqlValue]>,
    ) -> CasResult<Vec<RowId>> {
        let idx = self
            .indexes
            .get(index_name)
            .ok_or_else(|| CasError::NotFound(index_name.into()))?;
        self.ensure_complete(&idx.meta)?;
        Ok(idx.range_scan(min, max))
    }

    /// Coluna que falta na linha, acrescentada por versão que não regravava as linhas, vale NULL, como na leitura.
    fn extract_index_key(meta: &IndexMeta, row_values: &[SqlValue]) -> Vec<SqlValue> {
        meta.column_indices.iter().map(|&i| row_values.get(i).cloned().unwrap_or(SqlValue::Null)).collect()
    }

    pub fn maintain_indexes_on_insert(
        &mut self,
        table: &str,
        row_values: &[SqlValue],
        rid: RowId,
    ) -> CasResult<()> {
        self.index_row(table, row_values, rid, None)
    }

    pub fn maintain_indexes_on_update(&mut self, table: &str, old: (&[SqlValue], RowId), new: (&[SqlValue], RowId)) -> CasResult<()> {
        self.maintain_indexes_on_delete(table, old.0, old.1)?;
        self.index_row(table, new.0, new.1, Some(old.0))
    }

    /// Devolve aos índices uma linha que já era da tabela. Um índice único refeito sobre linhas repetidas a recusaria, e a busca
    /// por ele deixaria de achá-la.
    pub fn restore_index_row(&mut self, table: &str, row_values: &[SqlValue], rid: RowId) -> CasResult<()> {
        self.index_row(table, row_values, rid, Some(row_values))
    }

    /// `before`: a linha como estava; a chave que ela já tinha não é conferida de novo.
    fn index_row(&mut self, table: &str, row_values: &[SqlValue], rid: RowId, before: Option<&[SqlValue]>) -> CasResult<()> {
        let mut idx_names: Vec<String> = self
            .indexes
            .iter()
            .filter(|(_, idx)| idx.meta.table == table)
            .map(|(k, _)| k.clone())
            .collect();
        if idx_names.is_empty() {
            return Ok(());
        }
        // Com mais de uma chave repetida, o erro cita sempre o mesmo índice.
        idx_names.sort();
        self.ensure_complete(&self.indexes[&idx_names[0]].meta)?;

        // Pre-validate all unique constraints before mutating any index
        let mut prepared = Vec::with_capacity(idx_names.len());
        for name in &idx_names {
            let idx = self.indexes.get(name).unwrap();
            let key = Self::extract_index_key(&idx.meta, row_values);
            let had = |old: &[SqlValue]| encode_key(&Self::extract_index_key(&idx.meta, old)) == encode_key(&key);
            if idx.meta.is_unique() && !before.is_some_and(had) {
                idx.check_unique_violation(&key, rid)?;
            }
            prepared.push((name.clone(), key));
        }

        // PERF: indices ficam em memoria; indexes.json so e regravado em checkpoint()/Drop (antes: a cada linha).
        self.mark_indexes_dirty().inspect_err(|_| self.forget_text_rows(table))?;
        for (name, key) in prepared {
            if let Some(idx) = self.indexes.get_mut(&name) {
                idx.insert_unchecked(&key, rid)?;
            }
        }
        Ok(())
    }

    pub fn maintain_indexes_on_delete(
        &mut self,
        table: &str,
        row_values: &[SqlValue],
        rid: RowId,
    ) -> CasResult<()> {
        let idx_names: Vec<String> = self
            .indexes
            .iter()
            .filter(|(_, idx)| idx.meta.table == table)
            .map(|(k, _)| k.clone())
            .collect();
        if idx_names.is_empty() {
            return Ok(());
        }

        self.mark_indexes_dirty()?; // PERF: ver maintain_indexes_on_insert
        for name in idx_names {
            let key = {
                let idx = self.indexes.get(&name).unwrap();
                Self::extract_index_key(&idx.meta, row_values)
            };
            if let Some(idx) = self.indexes.get_mut(&name) {
                idx.delete(&key, rid);
            }
        }
        Ok(())
    }

    pub fn verify_all_pages(&self) -> CasResult<IntegrityReport> {
        let bp = self.bp.lock().unwrap();
        let total_pages = bp.num_pages();
        let mut valid_pages = 0u64;
        let mut corrupt_pages = Vec::new();

        for pid in 0..total_pages {
            match bp.read_page_raw_for_verify(pid) {
                Ok(page) => {
                    let check = if page.header.flags & PAGE_FLAG_LOB != 0 {
                        LobManager::verify_lob_page(&page).map(|_| ())
                    } else {
                        page.validate_slots()
                    };
                    match check {
                        Ok(()) => valid_pages += 1,
                        Err(reason) => corrupt_pages.push(PageCorruption {
                            page_id: pid,
                            reason,
                        }),
                    }
                }
                Err(e) => {
                    corrupt_pages.push(PageCorruption {
                        page_id: pid,
                        reason: e.to_string(),
                    });
                }
            }
        }

        Ok(IntegrityReport {
            total_pages,
            valid_pages,
            corrupt_pages,
        })
    }

    pub fn begin_heap_snapshot(&self) -> std::io::Result<crate::HeapSnapshot> {
        self.bp.lock().map_err(|_| std::io::Error::other("Heap Raft indisponível."))?
            .begin_snapshot(&self.data_dir.join("casdata.db"))
    }

    pub fn buffer_pool_stats(&self) -> BufferPoolStats {
        self.bp.lock().unwrap().stats()
    }

    pub fn checkpoint(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        self.bp.lock().unwrap().flush()?;
        self.save_catalog()?;
        self.catalog_dirty = false;
        if !self.indexes.is_empty() || self.indexes_dirty {
            self.save_indexes()?;
        }
        self.opened_dirty = false;
        // PERF: heap e indices gravados e consistentes: o marcador de "indices defasados" pode sair.
        // Com tabela ilegível o marcador fica: cada abertura refaz os índices e volta a encontrá-la.
        if self.indexes_dirty && self.unreadable.is_empty() && self.imports_filled() {
            let _ = std::fs::remove_file(self.data_dir.join("indexes.dirty"));
            self.indexes_dirty = false;
        }
        Ok(())
    }
}

impl Drop for StorageManager {
    fn drop(&mut self) {
        if self.suspended() {
            return;
        }
        // PERF: encerramento normal grava o que ficou adiado (queda abrupta e coberta por indexes.dirty + WAL).
        if self.indexes_dirty || self.catalog_dirty {
            let _ = self.checkpoint();
        } else {
            let _ = self.bp.lock().map(|mut b| b.flush());
        }
    }
}

impl StorageEngine for StorageManager {
    fn create_table(&mut self, def: TableDef) -> CasResult<()> {
        StorageManager::create_table(self, def)
    }

    fn drop_table(&mut self, name: &str) -> CasResult<()> {
        StorageManager::drop_table(self, name)
    }

    fn insert_row(&mut self, table: &str, row: Vec<u8>) -> CasResult<()> {
        StorageManager::insert_row(self, table, row)
    }

    fn scan_rows(&self, table: &str) -> CasResult<Vec<Vec<u8>>> {
        StorageManager::scan_rows(self, table)
    }

    fn checkpoint(&mut self) -> CasResult<()> {
        StorageManager::checkpoint(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::IndexKind;
    use crate::page::PAGE_SIZE;
    use std::io::{Seek, SeekFrom};

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cassql_mgr_{}_{}",
            name,
            uuid::Uuid::new_v4()
        ))
    }

    #[derive(Default)]
    struct Chaves(BTreeMap<RowId, i32>);

    impl HeapIndex for Chaves {
        fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool {
            let Some(SqlValue::I32(key)) = values.first() else { return false };
            self.0.insert(rid, *key);
            true
        }

        fn remove(&mut self, rid: RowId) { self.0.remove(&rid); }
    }

    #[test]
    fn indice_transitorio_acompanha_heap_e_reconstroi_apos_carga() {
        let dir = temp_dir("indice_transitorio");
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        let def = || TableDef { name: "t".into(), columns: vec![], pages: vec![] };
        let row = |key| serde_json::to_vec(&[SqlValue::I32(key)]).unwrap();
        sm.create_table(def()).unwrap();
        assert!(sm.heap_index::<Chaves>("t").unwrap().0.is_empty());
        let rid = sm.insert_row_returning_id("t", row(1)).unwrap();
        let moved = sm.update_row("t", rid, row(2)).unwrap();
        assert_eq!(sm.heap_indexes["t"].version, sm.table_version("t"));
        assert_eq!(sm.heap_index::<Chaves>("t").unwrap().0, BTreeMap::from([(moved, 2)]));
        sm.delete_row("t", moved).unwrap();
        assert!(sm.heap_index::<Chaves>("t").unwrap().0.is_empty());
        sm.insert_rows_bulk("t", vec![row(3)]).unwrap();
        assert_ne!(sm.heap_indexes["t"].version, sm.table_version("t"));
        assert_eq!(sm.heap_index::<Chaves>("t").unwrap().0.values().copied().collect::<Vec<_>>(), [3]);
        sm.insert_row_returning_id("t", vec![1]).unwrap();
        assert!(sm.heap_index::<Chaves>("t").is_none());
        sm.truncate_table("t").unwrap();
        assert!(sm.heap_index::<Chaves>("t").unwrap().0.is_empty());
        sm.drop_table("t").unwrap();
        assert!(!sm.heap_indexes.contains_key("t"));
        sm.restore_table(def()).unwrap();
        let rid = sm.insert_row_returning_id("t", row(4)).unwrap();
        sm.commit_flush().unwrap();
        drop(sm);
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        assert!(sm.heap_indexes.is_empty());
        assert_eq!(sm.heap_index::<Chaves>("t").unwrap().0, BTreeMap::from([(rid, 4)]));
        drop(sm);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn json_e_gravado_em_fluxo() {
        struct EmFluxo(PathBuf);
        impl Serialize for EmFluxo {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(64))?;
                let parte = "a".repeat(1024 * 1024);
                for i in 0..64 {
                    seq.serialize_element(&parte)?;
                    if i == 2 {
                        assert!(std::fs::metadata(&self.0).unwrap().len() >= 1024 * 1024);
                    }
                }
                seq.end()
            }
        }
        let dir = temp_dir("json_fluxo");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dados.json");
        atomic_write_json(&path, &EmFluxo(path.with_extension("json.tmp"))).unwrap();
        assert!(std::fs::metadata(path).unwrap().len() >= 64 * 1024 * 1024);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn arquivo_igual_ao_de_antes() {
        let dir = temp_dir("json_igual");
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        sm.create_table(TableDef { name: "t".into(), columns: vec![], pages: vec![] }).unwrap();
        sm.create_index(IndexMeta::new("i", "t", vec!["v".into()], vec![0], IndexKind::Nonclustered)).unwrap();
        let row = [SqlValue::I32(7)];
        let rid = sm.insert_row_returning_id("t", serde_json::to_vec(&row).unwrap()).unwrap();
        sm.maintain_indexes_on_insert("t", &row, rid).unwrap();
        sm.checkpoint().unwrap();
        assert_eq!(std::fs::read(dir.join("catalog.json")).unwrap(), serde_json::to_vec(&sm.catalog).unwrap());
        let index_store = IndexStoreRef { format: INDEX_KEY_FORMAT, indexes: &sm.indexes };
        assert_eq!(std::fs::read(dir.join("indexes.json")).unwrap(), serde_json::to_vec(&index_store).unwrap());
        drop(sm);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn falha_no_meio_mantem_o_anterior() {
        struct Falha;
        impl Serialize for Falha {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::{Error, SerializeSeq};
                let mut seq = serializer.serialize_seq(None)?;
                seq.serialize_element(&"a".repeat(2 * 1024 * 1024))?;
                Err(S::Error::custom("falha após gravar parte do arquivo"))
            }
        }
        let dir = temp_dir("json_falha");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dados.json");
        atomic_write_json(&path, &"anterior").unwrap();
        assert!(matches!(atomic_write_json(&path, &Falha), Err(CasError::Serde(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"\"anterior\"");
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
            assert!(matches!(atomic_write_json(&path, &"novo"), Err(CasError::Io(_))));
            assert_eq!(std::fs::read(&path).unwrap(), b"\"anterior\"");
            drop(lock);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "medição em release com um milhão de entradas de índice"]
    fn mede_checkpoint_de_indice_com_um_milhao() {
        let dir = temp_dir("checkpoint_milhao");
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        sm.create_table(TableDef { name: "t".into(), columns: vec![], pages: vec![] }).unwrap();
        let mut index = BTreeIndex::new(IndexMeta::new("i", "t", vec!["v".into()], vec![0], IndexKind::Nonclustered));
        for n in 0..1_000_000 {
            index.insert(&[SqlValue::I32(n)], RowId::new((n / 128) as u64, (n % 128) as u16)).unwrap();
        }
        sm.indexes.insert("i".into(), index);
        sm.mark_indexes_dirty().unwrap();
        let baseline = std::time::Instant::now();
        let before = IndexStoreRef { format: INDEX_KEY_FORMAT, indexes: &sm.indexes };
        let bytes = serde_json::to_vec(&before).unwrap();
        let mut file = std::fs::File::create(dir.join("baseline.json")).unwrap();
        file.write_all(&bytes).unwrap();
        file.flush().unwrap();
        file.sync_all().unwrap();
        drop(file);
        let baseline_ms = baseline.elapsed().as_secs_f64() * 1000.0;
        let size = bytes.len();
        drop(bytes);
        let start = std::time::Instant::now();
        sm.checkpoint().unwrap();
        let checkpoint_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(std::fs::metadata(dir.join("indexes.json")).unwrap().len(), size as u64);
        println!("baseline_ms={baseline_ms:.3} checkpoint_ms={checkpoint_ms:.3} bytes={size}");
        drop(sm);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn raft_delete_reserva_sobrevive_a_compactacao_slots_e_eviction() {
        use crate::page::{PAGE_HEADER_SIZE, SLOT_SIZE};

        let mut sm = StorageManager::open_with_buffer_pool(temp_dir("raft_delete"), 16).unwrap();
        sm.create_table(TableDef { name: "t".into(), columns: vec![], pages: vec![] }).unwrap();
        let insert = |sm: &mut StorageManager, size| sm.insert_row_returning_id("t", vec![1; size]).unwrap();
        let before = vec![1; 2048];
        let reserved = insert(&mut sm, before.len());
        let updated = insert(&mut sm, 2048);
        let disposable = insert(&mut sm, 2048);
        let filler = PAGE_SIZE - PAGE_HEADER_SIZE - 4 * SLOT_SIZE - 3 * 2048 - 24;
        assert_eq!(insert(&mut sm, filler).page_id, reserved.page_id);
        let owner = TxnId(1);
        sm.reserve_raft_delete(owner, "t", reserved).unwrap();
        assert!(sm.get_row(reserved).unwrap().is_none());
        assert!(sm.delete_row("t", disposable).unwrap());
        // Sem espaço contíguo: UPDATE compacta, descartando só o DELETE comum.
        assert_eq!(sm.update_row("t", updated, vec![2; 3072]).unwrap(), updated);
        let mut last = reserved;
        while last.page_id == reserved.page_id {
            last = insert(&mut sm, 1);
        }
        for _ in 0..17 {
            insert(&mut sm, MAX_INLINE_RECORD_SIZE);
        }
        let misses = sm.buffer_pool_stats().misses;
        sm.restore_raft_delete(owner, "t", reserved, &before).unwrap();
        assert!(sm.buffer_pool_stats().misses > misses);
        assert_eq!(sm.get_row(reserved).unwrap().unwrap(), before);
        assert!(sm.get_row(disposable).unwrap().is_none());
        assert!(!sm.has_raft_delete_reservations());
        sm.checkpoint().unwrap();
        assert!(sm.verify_all_pages().unwrap().is_ok());
    }

    #[test]
    fn raft_delete_commit_libera_espaco_e_lob_sem_alterar_rowid() {
        let mut sm = StorageManager::open(temp_dir("raft_delete_lob")).unwrap();
        sm.create_table(TableDef { name: "t".into(), columns: vec![], pages: vec![] }).unwrap();
        let before = vec![3; PAGE_SIZE * 2];
        let lob = sm.insert_row_returning_id("t", before.clone()).unwrap();
        let inline = sm.insert_row_returning_id("t", vec![2; 2048]).unwrap();
        let owner = TxnId(1);
        let ptr = {
            let page = sm.bp.lock().unwrap().get(lob.page_id).unwrap();
            LobPointer::from_bytes(&page.read_record(lob.slot_id).unwrap()).unwrap()
        };
        sm.reserve_raft_delete(owner, "t", lob).unwrap();
        sm.restore_raft_delete(owner, "t", lob, &before).unwrap();
        assert_eq!(sm.get_row(lob).unwrap().unwrap(), before);
        sm.reserve_raft_delete(owner, "t", lob).unwrap();
        let other = TxnId(2);
        sm.reserve_raft_delete(other, "t", inline).unwrap();
        let free = sm.bp.lock().unwrap().get(lob.page_id).unwrap().free_space();
        sm.commit_raft_deletes(owner).unwrap();
        let mut bp = sm.bp.lock().unwrap();
        let page = bp.get(lob.page_id).unwrap();
        assert_eq!(page.header.num_slots, 2);
        assert_eq!(page.free_space(), free + LobPointer::ENCODED_SIZE);
        assert!(page.has_delete_reservations());
        assert_ne!(bp.get(ptr.head_page_id).unwrap().header.flags, PAGE_FLAG_LOB);
        drop(bp);
        assert!(sm.scan_rows("t").unwrap().is_empty());
        sm.restore_raft_delete(other, "t", inline, &vec![2; 2048]).unwrap();
        assert_eq!(sm.scan_rows_with_ids("t").unwrap(), vec![(inline, vec![2; 2048])]);
        sm.reserve_raft_delete(other, "t", inline).unwrap();
        sm.commit_raft_deletes(other).unwrap();
        assert!(!sm.has_raft_delete_reservations());
        sm.checkpoint().unwrap();
        let bp = sm.bp.lock().unwrap();
        let page = bp.read_page_raw_for_verify(lob.page_id).unwrap();
        assert_eq!(page.free_space(), free + LobPointer::ENCODED_SIZE + 2048);
        assert!(!page.has_delete_reservations());
        assert!((0..bp.num_pages()).all(|pid| bp.read_page_raw_for_verify(pid).unwrap().header.flags != PAGE_FLAG_LOB));
    }

    #[test]
    fn reclaim_pages_igual_com_e_sem_reabertura() {
        let run = |reopen: bool| {
            let dir = temp_dir("reclaim");
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            sm.create_table(TableDef { name: "t".into(), columns: vec![], pages: vec![] }).unwrap();
            sm.ensure_new_format().unwrap();
            let rows: Vec<_> = (0..12).map(|_| sm.insert_row_returning_id("t", vec![1; 4000]).unwrap()).collect();
            for &rid in &rows[..6] {
                assert!(sm.delete_row("t", rid).unwrap());
            }
            LobManager::write_lob(&mut sm.bp.lock().unwrap(), &[2; PAGE_SIZE * 2]).unwrap();
            let long = sm.insert_row_returning_id("t", vec![4; PAGE_SIZE * 2]).unwrap();
            let ptr = {
                let page = sm.bp.lock().unwrap().get(long.page_id).unwrap();
                LobPointer::from_bytes(&page.read_record(long.slot_id).unwrap()).unwrap()
            };
            assert!(sm.delete_row("t", long).unwrap());
            let freed = LobManager::delete_lob(&mut sm.bp.lock().unwrap(), ptr).unwrap();
            assert!(!freed.is_empty());
            sm.checkpoint().unwrap();
            if reopen {
                drop(sm);
                sm = StorageManager::open(dir.clone()).unwrap();
            }
            let reclaimed = sm.reclaim_pages(&BTreeSet::from(["t".to_string()])).unwrap();
            let table = &sm.catalog.tables["t"];
            let result = (reclaimed, table.pages.clone(), table.free_pages.clone());
            assert!(sm.page_ownership_conflicts().unwrap().is_empty());
            assert!(freed.iter().all(|pid| result.2.contains(pid)));
            cassql_core::det::raft_sql_v2_scope(1, || sm.insert_row_returning_id("t", vec![3; PAGE_SIZE])).unwrap();
            assert!(sm.catalog.tables["t"].free_pages.len() < result.2.len());
            drop(sm);
            let _ = std::fs::remove_dir_all(dir);
            result
        };
        let result = run(false);
        assert!(result.0 > 0 && result.0 == result.2.len());
        assert_eq!(result, run(true));
    }

    #[test]
    fn test_storage_manager_crud_lob_and_truncate() {
        let dir = temp_dir("crud");
        let lob_payload: Vec<u8> = (0..36_000usize).map(|i| (i % 239) as u8).collect();

        let (r1, r2, r_lob) = {
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            sm.create_table(TableDef {
                name: "items".into(),
                columns: vec![
                    ColumnDef { name: "id".into(), type_name: "INT".into(), nullable: false },
                    ColumnDef { name: "body".into(), type_name: "VARBINARY".into(), nullable: true },
                ],
                pages: vec![],
            })
            .unwrap();

            let r1 = sm.insert_row_returning_id("items", b"row-one".to_vec()).unwrap();
            let r2 = sm.insert_row_returning_id("items", b"row-two".to_vec()).unwrap();
            let r_lob = sm.insert_row_returning_id("items", lob_payload.clone()).unwrap();

            assert_eq!(sm.get_row(r1).unwrap().unwrap(), b"row-one");
            assert_eq!(sm.get_row(r_lob).unwrap().unwrap(), lob_payload);

            // Update inline row in-place
            let r1_new = sm.update_row("items", r1, b"row-1!".to_vec()).unwrap();
            assert_eq!(r1_new, r1);
            assert_eq!(sm.get_row(r1_new).unwrap().unwrap(), b"row-1!");

            // Update LOB row to inline
            let r_lob_new = sm.update_row("items", r_lob, b"shrunk".to_vec()).unwrap();
            assert_eq!(sm.get_row(r_lob_new).unwrap().unwrap(), b"shrunk");

            // Delete r2
            assert!(sm.delete_row("items", r2).unwrap());
            assert!(!sm.delete_row("items", r2).unwrap());
            assert!(sm.get_row(r2).unwrap().is_none());

            // Update r1 to a new LOB > 32KB
            let r1_lob = sm.update_row("items", r1_new, lob_payload.clone()).unwrap();
            assert_eq!(sm.get_row(r1_lob).unwrap().unwrap(), lob_payload);

            (r1_lob, r2, r_lob_new)
        };

        // Reopen from disk to verify persistence and atomic catalog save
        {
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            assert_eq!(sm.get_row(r1).unwrap().unwrap(), lob_payload);
            assert!(sm.get_row(r2).unwrap().is_none());
            assert_eq!(sm.get_row(r_lob).unwrap().unwrap(), b"shrunk");
            assert_eq!(sm.scan_rows_with_ids("items").unwrap().len(), 2);

            let report = sm.verify_all_pages().unwrap();
            assert!(report.is_ok(), "expected clean integrity report, got {:?}", report);
            assert_eq!(report.valid_pages, report.total_pages);

            // Truncate table
            sm.truncate_table("items").unwrap();
            assert!(sm.scan_rows("items").unwrap().is_empty());
            assert!(sm.verify_all_pages().unwrap().is_ok());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_storage_manager_indexes_and_restart() {
        let dir = temp_dir("indexes");
        {
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            sm.create_table(TableDef {
                name: "users".into(),
                columns: vec![
                    ColumnDef { name: "id".into(), type_name: "INT".into(), nullable: false },
                    ColumnDef { name: "email".into(), type_name: "NVARCHAR".into(), nullable: false },
                ],
                pages: vec![],
            })
            .unwrap();

            sm.create_index(IndexMeta::new(
                "pk_users",
                "users",
                vec!["id".into()],
                vec![0],
                IndexKind::Clustered,
            ))
            .unwrap();
            sm.create_index(IndexMeta::new(
                "uq_users_email",
                "users",
                vec!["email".into()],
                vec![1],
                IndexKind::Unique,
            ))
            .unwrap();

            let r1 = sm.insert_row_returning_id("users", b"alice".to_vec()).unwrap();
            sm.maintain_indexes_on_insert(
                "users",
                &[SqlValue::I32(1), SqlValue::String("a@example.com".into())],
                r1,
            )
            .unwrap();

            let r2 = sm.insert_row_returning_id("users", b"bob".to_vec()).unwrap();
            sm.maintain_indexes_on_insert(
                "users",
                &[SqlValue::I32(2), SqlValue::String("b@example.com".into())],
                r2,
            )
            .unwrap();

            // Duplicate unique email fails WITHOUT polluting pk_users
            let r3 = sm.insert_row_returning_id("users", b"dup".to_vec()).unwrap();
            let err = sm
                .maintain_indexes_on_insert(
                    "users",
                    &[SqlValue::I32(3), SqlValue::String("a@example.com".into())],
                    r3,
                )
                .unwrap_err();
            assert!(matches!(err, CasError::Sql { number: 2601, .. }));
            assert!(sm.index_seek("pk_users", &[SqlValue::I32(3)]).unwrap().is_empty());
        }

        // Restart and verify indexes survive
        {
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            assert_eq!(sm.list_indexes().len(), 2);
            assert!(sm.get_index("uq_users_email").is_some());

            let found = sm
                .index_seek("uq_users_email", &[SqlValue::String("b@example.com".into())])
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(sm.get_row(found[0]).unwrap().unwrap(), b"bob");

            let range = sm
                .index_range_scan("pk_users", Some(&[SqlValue::I32(1)]), Some(&[SqlValue::I32(2)]))
                .unwrap();
            assert_eq!(range.len(), 2);

            sm.maintain_indexes_on_delete(
                "users",
                &[SqlValue::I32(2), SqlValue::String("b@example.com".into())],
                found[0],
            )
            .unwrap();
            assert!(sm
                .index_seek("uq_users_email", &[SqlValue::String("b@example.com".into())])
                .unwrap()
                .is_empty());

            sm.drop_index("uq_users_email").unwrap();
            assert_eq!(sm.list_indexes().len(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Diretorio gravado por um binario anterior (linhas e chaves de indice em microssegundos): a abertura
    // refaz as chaves em ticks de 100 ns a partir do heap, uma unica vez.
    #[test]
    fn test_legacy_micros_index_keys_are_rebuilt_on_open() {
        let dir = temp_dir("legacy_idx");
        let micros: i64 = 1_767_323_045_123_456; // 2026-01-02 03:04:05.123456
        let rid = {
            let mut sm = StorageManager::open(dir.clone()).unwrap();
            sm.create_table(TableDef {
                name: "ev".into(),
                columns: vec![ColumnDef { name: "at".into(), type_name: "datetime2(7)".into(), nullable: false }],
                pages: vec![],
            })
            .unwrap();
            sm.create_index(IndexMeta::new("ix_at", "ev", vec!["at".into()], vec![0], IndexKind::Nonclustered))
                .unwrap();
            let legacy_row = format!(r#"[{{"DateTime":{micros}}}]"#).into_bytes();
            let rid = sm.insert_row_returning_id("ev", legacy_row).unwrap();
            // a chave antiga era o proprio numero de microssegundos
            sm.maintain_indexes_on_insert("ev", &[SqlValue::DateTime(micros)], rid).unwrap();
            sm.checkpoint().unwrap();
            rid
        };
        let path = dir.join("indexes.json");
        let old = std::fs::read_to_string(&path).unwrap();
        assert!(old.contains(r#""format":3"#));
        std::fs::write(&path, old.replace(r#""format":3,"#, "")).unwrap();

        {
            let sm = StorageManager::open(dir.clone()).unwrap();
            assert_eq!(sm.index_seek("ix_at", &[SqlValue::DateTime(micros * 10)]).unwrap(), vec![rid]);
            assert!(sm.index_seek("ix_at", &[SqlValue::DateTime(micros)]).unwrap().is_empty());
        }
        // o fechamento regravou o arquivo no formato atual: a proxima abertura nao reconstroi de novo
        assert!(std::fs::read_to_string(&path).unwrap().contains(r#""format":3"#));
        assert!(!dir.join("indexes.dirty").exists());
        let sm = StorageManager::open(dir.clone()).unwrap();
        assert_eq!(sm.index_seek("ix_at", &[SqlValue::DateTime(micros * 10)]).unwrap(), vec![rid]);
        drop(sm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_storage_manager_verify_all_pages_detects_corruption() {
        let dir = temp_dir("verify");
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        sm.create_table(TableDef {
            name: "t".into(),
            columns: vec![ColumnDef { name: "x".into(), type_name: "INT".into(), nullable: false }],
            pages: vec![],
        })
        .unwrap();
        sm.insert_row("t", b"hello".to_vec()).unwrap();
        assert!(sm.verify_all_pages().unwrap().is_ok());

        let stats = sm.buffer_pool_stats();
        assert!(stats.capacity > 0);
        assert!(stats.cached_pages >= 1);

        // Corrupt page 0 on disk
        {
            let db_path = dir.join("casdata.db");
            let mut f = OpenOptions::new().read(true).write(true).open(&db_path).unwrap();
            f.seek(SeekFrom::Start((PAGE_SIZE - 2) as u64)).unwrap();
            f.write_all(&[0xFF, 0xFF]).unwrap();
            f.sync_all().unwrap();
        }

        let report = sm.verify_all_pages().unwrap();
        assert!(!report.is_ok());
        assert_eq!(report.corrupt_pages.len(), 1);
        assert_eq!(report.corrupt_pages[0].page_id, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tabela(name: &str) -> TableDef {
        TableDef { name: name.into(), columns: vec![ColumnDef { name: "v".into(), type_name: "INT".into(), nullable: false }], pages: Vec::new() }
    }

    /// Cadeia de linha grande em ciclo e ponteiro inválido: só a tabela deles fica ilegível, e a abertura termina.
    #[test]
    fn linha_grande_danificada_nao_prende_nem_impede_a_abertura() {
        for cycle in [false, true] {
            let (done, wait) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut sm = StorageManager::open(temp_dir("lob_danificado")).unwrap();
                sm.create_table(tabela("t")).unwrap();
                sm.create_table(tabela("outra")).unwrap();
                sm.insert_row("outra", vec![2; 10]).unwrap();
                let rid = sm.insert_row_returning_id("t", vec![1; 20_000]).unwrap();
                let lost = {
                    let mut bp = sm.bp.lock().unwrap();
                    let mut page = bp.get(rid.page_id).unwrap();
                    let raw = page.read_record(rid.slot_id).unwrap();
                    if cycle {
                        let first = LobPointer::from_bytes(&raw).unwrap().head_page_id;
                        let (mut lob, s) = (bp.get(first).unwrap(), PAGE_HEADER_SIZE);
                        lob.data[s + 4..s + 12].copy_from_slice(&first.to_le_bytes());
                        let len = u32::from_le_bytes(lob.data[s + 12..s + 16].try_into().unwrap()) as usize;
                        let crc = crc32fast::hash(&[&lob.data[s..s + 20], &lob.data[s + 24..s + 24 + len]].concat());
                        lob.data[s + 20..s + 24].copy_from_slice(&crc.to_le_bytes());
                        lob.update_header();
                        assert_eq!(LobManager::verify_lob_page(&lob).unwrap().0, first);
                        bp.put(lob, true).unwrap();
                    } else {
                        let at = page.data.windows(raw.len()).position(|w| w == raw).unwrap();
                        page.data[at] ^= 0xFF;
                        page.update_header();
                        bp.put(page, true).unwrap();
                    }
                    bp.allocate_page().unwrap()
                };
                let out = sm.settle_unreadable_pages(BTreeSet::from([lost])).unwrap();
                assert_eq!(out.iter().map(|(table, _)| table.as_str()).collect::<Vec<_>>(), ["t"]);
                assert!(sm.scan_rows("t").is_err());
                assert_eq!(sm.scan_rows("outra").unwrap().len(), 1);
                done.send(()).unwrap();
            });
            wait.recv_timeout(std::time::Duration::from_secs(20)).unwrap_or_else(|e| panic!("ciclo={cycle}: {e}"));
        }
    }

    /// Importação: o arquivo só é gravado no checkpoint. Com o de outra sessão no meio, uma queda refaz os índices das linhas.
    #[test]
    fn indice_importado_pela_metade_nao_vale_depois_da_queda() {
        let dir = temp_dir("importacao");
        let row = |v: i32| serde_json::to_vec(&[SqlValue::I32(v)]).unwrap();
        let index = |table: &str| IndexMeta::new(format!("{table}::ix"), table, vec!["v".into()], vec![0], IndexKind::Nonclustered);
        // Queda agora: a pasta é copiada com o motor aberto.
        let crash = |when: &str, expected: usize| {
            let copy = temp_dir("importacao_queda");
            std::fs::create_dir_all(&copy).unwrap();
            for item in std::fs::read_dir(&dir).unwrap().map(Result::unwrap) {
                std::fs::copy(item.path(), copy.join(item.file_name())).unwrap();
            }
            let sm = StorageManager::open(copy.clone()).unwrap();
            for name in sm.list_indexes().into_iter().map(|i| i.name) {
                sm.verify_index(&name, || Ok(())).unwrap_or_else(|e| panic!("{when}: {name}: {e}"));
            }
            assert_eq!(sm.list_indexes().len(), expected, "{when}");
            drop(sm);
            let _ = std::fs::remove_dir_all(copy);
        };
        let (file, marker) = (dir.join("indexes.json"), dir.join("indexes.dirty"));
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        for table in ["antiga", "nova", "vazia"] {
            sm.create_table(tabela(table)).unwrap();
        }
        sm.create_index(index("antiga")).unwrap();
        let old = sm.insert_row_returning_id("antiga", row(1)).unwrap();
        sm.maintain_indexes_on_insert("antiga", &[SqlValue::I32(1)], old).unwrap();
        sm.checkpoint().unwrap();
        sm.insert_rows_append("nova", (0..5000).map(row).collect()).unwrap();
        sm.commit_flush().unwrap();
        let rows = sm.scan_rows_with_ids("nova").unwrap();

        let saved = std::fs::read(&file).unwrap();
        sm.create_index_for_import(index("nova")).unwrap();
        sm.create_index_for_import(index("vazia")).unwrap();
        assert!(marker.exists());
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        crash("criados", 1);
        for (i, (rid, _)) in rows.iter().enumerate() {
            if i % 1000 == 0 {
                sm.checkpoint().unwrap();
                assert!(marker.exists(), "{i}");
                crash(&format!("{i} linhas"), 3);
            }
            sm.restore_index_row("nova", &[SqlValue::I32(i as i32)], *rid).unwrap();
        }
        // Sem poder gravar o arquivo, o erro aparece e o marcador fica.
        std::fs::create_dir(dir.join("indexes.json.tmp")).unwrap();
        assert!(sm.checkpoint().is_err() && marker.exists());
        std::fs::remove_dir(dir.join("indexes.json.tmp")).unwrap();
        crash("falha no fim", 3);
        sm.checkpoint().unwrap();
        assert!(!marker.exists());
        crash("completa", 3);

        // Importação desfeita: os índices somem com a tabela e não prendem o marcador.
        sm.create_table(tabela("outra")).unwrap();
        sm.insert_rows_append("outra", vec![row(1)]).unwrap();
        sm.create_index_for_import(index("outra")).unwrap();
        sm.drop_table("outra").unwrap();
        crash("desfeita", 3);
        sm.checkpoint().unwrap();
        assert!(!marker.exists());
        for table in ["antiga", "nova", "vazia"] {
            sm.drop_table(table).unwrap();
        }
        sm.checkpoint().unwrap();
        crash("sem nenhum", 0);
        drop(sm);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Índice com uma chave só em 100 mil linhas: a conferência passa uma vez por ele.
    #[test]
    fn conferencia_de_indice_com_chaves_iguais_nao_e_quadratica() {
        let mut sm = StorageManager::open(temp_dir("confere_indice")).unwrap();
        sm.create_table(tabela("t")).unwrap();
        sm.create_index(IndexMeta::new("ix", "t", vec!["v".into()], vec![0], IndexKind::Nonclustered)).unwrap();
        let row = serde_json::to_vec(&[SqlValue::I32(7)]).unwrap();
        for _ in 0..100_000 {
            let rid = sm.insert_row_returning_id("t", row.clone()).unwrap();
            sm.maintain_indexes_on_insert("t", &[SqlValue::I32(7)], rid).unwrap();
        }
        let mut rows = sm.scan_rows_with_ids("t").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(sm.index_mismatches("ix", &rows).unwrap(), (0, 0));
        let elapsed = started.elapsed();
        println!("conferência: {elapsed:?}");
        assert!(elapsed.as_secs() < 5, "{elapsed:?}");
        // Uma linha que o índice não tem, uma entrada sem linha e uma linha com outra chave, que conta nos dois.
        rows.push((RowId::new(9_999_999, 0), row));
        rows.remove(0);
        rows[0].1 = serde_json::to_vec(&[SqlValue::I32(8)]).unwrap();
        assert_eq!(sm.index_mismatches("ix", &rows).unwrap(), (2, 2));
    }

    /// Arquivo de índice danificado, com a mesma linha duas vezes na chave: a repetida sobra, e não esconde a linha que falta.
    #[test]
    fn conferencia_de_indice_com_entrada_repetida() {
        let mut sm = StorageManager::open(temp_dir("entrada_repetida")).unwrap();
        sm.create_table(tabela("t")).unwrap();
        sm.create_index(IndexMeta::new("ix", "t", vec!["v".into()], vec![0], IndexKind::Nonclustered)).unwrap();
        let row = serde_json::to_vec(&[SqlValue::I32(7)]).unwrap();
        let rid = sm.insert_row_returning_id("t", row.clone()).unwrap();
        sm.maintain_indexes_on_insert("t", &[SqlValue::I32(7)], rid).unwrap();
        let mut index = serde_json::to_value(&sm.indexes["ix"]).unwrap();
        let entries = index["root"]["Leaf"]["values"][0].as_array_mut().unwrap();
        entries.push(entries[0].clone());
        sm.indexes.insert("ix".into(), serde_json::from_value(index).unwrap());
        assert_eq!(sm.index_mismatches("ix", &sm.scan_rows_with_ids("t").unwrap()).unwrap(), (0, 1));
        sm.insert_row_returning_id("t", row).unwrap();
        assert_eq!(sm.index_mismatches("ix", &sm.scan_rows_with_ids("t").unwrap()).unwrap(), (1, 1));
    }

    #[test]
    fn test_storage_manager_open_with_buffer_pool_capacity() {
        let dir_default = temp_dir("bp_default");
        let sm_default = StorageManager::open(dir_default.clone()).unwrap();
        assert_eq!(sm_default.buffer_pool_stats().capacity, 256);
        drop(sm_default);
        let _ = std::fs::remove_dir_all(&dir_default);

        let dir_custom = temp_dir("bp_custom");
        let sm_custom = StorageManager::open_with_buffer_pool(dir_custom.clone(), 512).unwrap();
        assert_eq!(sm_custom.buffer_pool_stats().capacity, 512);
        drop(sm_custom);
        let _ = std::fs::remove_dir_all(&dir_custom);

        let dir_min = temp_dir("bp_min");
        let sm_min = StorageManager::open_with_buffer_pool(dir_min.clone(), 4).unwrap();
        assert_eq!(sm_min.buffer_pool_stats().capacity, 16);
        drop(sm_min);
        let _ = std::fs::remove_dir_all(&dir_min);
    }

    /// No teto, quem não coube não lê nada para tentar de novo, até haver folga. Exclusão, TRUNCATE, DROP e banco fechado devolvem o espaço.
    #[test]
    fn teto_das_linhas_por_texto() {
        use crate::btree::{IndexKind, TEXT_ROWS};
        let dir = std::env::temp_dir().join(format!("cassql_teto_texto_{}", uuid::Uuid::new_v4()));
        let mut sm = StorageManager::open(dir.clone()).unwrap();
        let text = |i: usize| SqlValue::String(format!("Nome {i}"));
        let fill = |sm: &mut StorageManager, table: &str, rows: std::ops::Range<usize>, indexed: bool| {
            rows.map(|i| {
                let row = [text(i)];
                let rid = sm.insert_row_returning_id(table, serde_json::to_vec(&row).unwrap()).unwrap();
                if indexed { sm.maintain_indexes_on_insert(table, &row, rid).unwrap(); }
                rid
            }).collect::<Vec<_>>()
        };
        // (linhas achadas, leu páginas, entradas na conta)
        let find = |sm: &mut StorageManager, table: &str| {
            let read = |sm: &StorageManager| { let s = sm.buffer_pool_stats(); s.hits + s.misses };
            let before = read(sm);
            let found = sm.index_text_rows(&format!("{table}::ix"), &text(5)).unwrap().map(|rows| rows.len());
            (found, read(sm) > before, TEXT_ROWS.load(std::sync::atomic::Ordering::Relaxed))
        };
        for table in ["a", "b", "c"] {
            sm.create_table(TableDef { name: table.into(), columns: vec![], pages: vec![] }).unwrap();
            sm.create_index(IndexMeta::new(format!("{table}::ix"), table, vec!["k".into()], vec![0], IndexKind::Nonclustered)).unwrap();
        }
        let mut rids = fill(&mut sm, "a", 0..600, true);
        fill(&mut sm, "b", 0..600, true);
        assert_eq!(find(&mut sm, "a"), (Some(1), true, 600));
        for _ in 0..3 {
            assert_eq!(find(&mut sm, "b"), (None, false, 600), "não cabe junto com o outro");
            assert_eq!(find(&mut sm, "a"), (Some(1), false, 600), "continua montado");
        }
        rids.extend(fill(&mut sm, "a", 600..1000, true));
        assert_eq!(find(&mut sm, "a"), (Some(1), false, 1000));
        rids.extend(fill(&mut sm, "a", 1000..1001, true));
        assert_eq!(find(&mut sm, "a"), (None, false, 0), "cresceu além do teto");
        let remove = |sm: &mut StorageManager, i: usize| {
            sm.maintain_indexes_on_delete("a", &[text(i)], rids[i]).unwrap();
            assert!(sm.delete_row("a", rids[i]).unwrap());
        };
        (910..1001).for_each(|i| remove(&mut sm, i));
        assert_eq!(find(&mut sm, "a"), (None, false, 0), "ainda sem folga");
        (900..910).for_each(|i| remove(&mut sm, i));
        assert_eq!(find(&mut sm, "a"), (Some(1), true, 900));
        sm.forget_text_rows("a");
        assert_eq!(find(&mut sm, "b"), (Some(1), true, 600), "banco do outro fechado");
        sm.truncate_table("b").unwrap();
        assert_eq!(find(&mut sm, "b"), (Some(0), true, 0));
        sm.drop_table("b").unwrap();
        assert_eq!(find(&mut sm, "a"), (Some(1), true, 900));
        sm.drop_index("a::ix").unwrap();
        // Índice com entradas a menos, de versão anterior: a montagem para no meio, uma vez só.
        fill(&mut sm, "c", 0..1100, false);
        assert_eq!(find(&mut sm, "c"), (None, true, 0));
        assert_eq!(find(&mut sm, "c"), (None, false, 0));
        drop(sm);
        let _ = std::fs::remove_dir_all(dir);
    }
}
