use crate::btree::{BTreeIndex, IndexMeta};
use crate::buffer_pool::{BufferPool, BufferPoolStats};
use crate::lob::{LobManager, LobPointer, MAX_INLINE_RECORD_SIZE};
use crate::page::{Page, RowId, PAGE_FLAG_LOB, SLOT_FLAG_LOB_PTR};
use crate::{ColumnDef, StorageEngine, TableDef};
use cassql_core::{CasError, CasResult, TxnId};
use cassql_types::SqlValue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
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
const INDEX_KEY_FORMAT: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> CasResult<()> {
    // PERF: JSON compacto (o formato "pretty" multiplicava por ~10x o tamanho de indexes.json: 1 numero por linha).
    let bytes = serde_json::to_vec(value).map_err(|e| CasError::Serde(e.to_string()))?;
    let tmp_path = path.with_extension("json.tmp");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.flush()?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

pub struct StorageManager {
    recovery_required: bool,
    data_dir: PathBuf,
    bp: Arc<Mutex<BufferPool>>,
    catalog: Catalog,
    indexes: HashMap<String, BTreeIndex>,
    // PERF: persistencia adiada. Indices/catalogo de paginas so vao ao disco em checkpoint()/commit_flush()/Drop;
    // `indexes.dirty` (arquivo marcador) faz o open reconstruir os indices a partir do heap apos uma queda.
    catalog_dirty: bool,
    indexes_dirty: bool,
    // O slot conserva a imagem no disco; o mapa só identifica o dono durante a aplicação.
    delete_reservations: HashMap<TxnId, BTreeSet<RowId>>,
    // PERF: versao por tabela (contador global monotonico entre instancias) para caches derivados do executor.
    versions: HashMap<String, u64>,
}

static TABLE_VERSION_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl StorageManager {
    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        Self::open_with_buffer_pool(data_dir, 256)
    }

    pub fn open_with_buffer_pool(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let db_path = data_dir.join("casdata.db");
        let bp = BufferPool::open(db_path, buffer_pool_pages.max(16))?;
        let catalog_path = data_dir.join("catalog.json");
        let catalog = if catalog_path.exists() {
            let s = std::fs::read_to_string(&catalog_path)?;
            serde_json::from_str(&s).unwrap_or_default()
        } else {
            Catalog::default()
        };
        let indexes_path = data_dir.join("indexes.json");
        let index_store: IndexStore = if indexes_path.exists() {
            let s = std::fs::read_to_string(&indexes_path)?;
            serde_json::from_str(&s).unwrap_or_default()
        } else {
            IndexStore::default()
        };
        // Indices gravados com chaves no formato antigo (microssegundos) sao refeitos do heap uma unica vez.
        let old_keys = !index_store.indexes.is_empty() && index_store.format < INDEX_KEY_FORMAT;
        let needs_rebuild = old_keys || data_dir.join("indexes.dirty").exists();
        let mut sm = Self {
            recovery_required: false,
            data_dir,
            bp: Arc::new(Mutex::new(bp)),
            catalog,
            indexes: index_store.indexes,
            catalog_dirty: false,
            indexes_dirty: needs_rebuild,
            delete_reservations: HashMap::new(),
            versions: HashMap::new(),
        };
        if needs_rebuild {
            // PERF: queda com indices nao gravados: reconstroi do heap (linhas em JSON; as demais sao ignoradas).
            let _ = sm.rebuild_indexes_from_heap();
        }
        Ok(sm)
    }

    pub fn require_recovery(&mut self) {
        self.recovery_required = true;
    }

    pub fn ensure_writable(&self) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        if self.recovery_required {
            return Err(CasError::Storage("Gravação suspensa até a recuperação do motor".into()));
        }
        Ok(())
    }

    fn rebuild_indexes_from_heap(&mut self) -> CasResult<()> {
        let tables: Vec<String> = self
            .indexes
            .values()
            .map(|i| i.meta.table.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        for idx in self.indexes.values_mut() {
            idx.clear();
        }
        for t in tables {
            if !self.catalog.tables.contains_key(&t) {
                continue;
            }
            for (rid, raw) in self.scan_rows_with_ids(&t)? {
                let Ok(vals) = serde_json::from_slice::<Vec<SqlValue>>(&raw) else {
                    continue;
                };
                for idx in self.indexes.values_mut() {
                    if idx.meta.table != t {
                        continue;
                    }
                    if let Ok(key) = Self::extract_index_key(&idx.meta, &vals) {
                        let _ = idx.insert_unchecked(&key, rid);
                    }
                }
            }
        }
        Ok(())
    }

    fn save_catalog(&self) -> CasResult<()> {
        atomic_write_json(&self.data_dir.join("catalog.json"), &self.catalog)
    }

    fn save_indexes(&self) -> CasResult<()> {
        let store = IndexStoreRef {
            format: INDEX_KEY_FORMAT,
            indexes: &self.indexes,
        };
        atomic_write_json(&self.data_dir.join("indexes.json"), &store)
    }

    /// PERF: indices em memoria passaram a ficar a frente do arquivo; grava o marcador (com fsync) uma vez por periodo.
    fn mark_indexes_dirty(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        if self.indexes_dirty {
            return Ok(());
        }
        let f = std::fs::File::create(self.data_dir.join("indexes.dirty"))?;
        f.sync_all()?;
        self.indexes_dirty = true;
        Ok(())
    }

    /// PERF: o motor registra aqui a entrega do buffer do WAL (protocolo WAL: log antes de pagina de dados).
    pub fn set_pre_write_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.bp.lock().unwrap().set_pre_write_hook(hook);
    }

    /// PERF: incrementa a versao da tabela (qualquer mutacao de linhas, criacao ou remocao).
    fn bump(&mut self, table: &str) {
        let n = TABLE_VERSION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self.versions.get_mut(table) {
            Some(v) => *v = n,
            None => {
                self.versions.insert(table.to_string(), n);
            }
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
            let page = bp.get(pid)?;
            for (slot_id, raw, flags) in page.iter_records_with_slots_and_flags() {
                let row = Self::decode_payload(&mut bp, raw, flags)?;
                f(RowId::new(pid, slot_id), &row)?;
            }
        }
        Ok(())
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
            },
        );
        self.bump(&def.name);
        self.catalog_dirty = false;
        self.save_catalog()
    }

    pub fn drop_table(&mut self, name: &str) -> CasResult<()> {
        self.ensure_writable()?;
        let Some(meta) = self.catalog.tables.remove(name) else {
            return Err(CasError::NotFound(name.into()));
        };
        self.bump(name);
        {
            let mut bp = self.bp.lock().unwrap();
            for pid in meta.pages {
                if let Ok(page) = bp.get(pid) {
                    for (_, raw, flags) in page.iter_records_with_slots_and_flags() {
                        if flags & SLOT_FLAG_LOB_PTR != 0 {
                            if let Ok(ptr) = LobPointer::from_bytes(&raw) {
                                let _ = LobManager::delete_lob(&mut bp, ptr);
                            }
                        }
                    }
                }
                let _ = bp.put(Page::new(pid), true);
            }
            let _ = bp.flush();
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
            self.save_indexes()?;
        }
        self.save_catalog()
    }

    pub fn table_columns(&self, name: &str) -> CasResult<Vec<ColumnDef>> {
        let m = self
            .catalog
            .tables
            .get(name)
            .ok_or_else(|| CasError::NotFound(name.into()))?;
        Ok(m.columns.iter().cloned().map(ColumnDef::from).collect())
    }

    pub fn table_pages(&self, name: &str) -> CasResult<Vec<u64>> {
        let m = self
            .catalog
            .tables
            .get(name)
            .ok_or_else(|| CasError::NotFound(name.into()))?;
        Ok(m.pages.clone())
    }

    pub fn list_tables(&self) -> Vec<String> {
        self.catalog.tables.keys().cloned().collect()
    }

    fn encode_payload(bp: &mut BufferPool, row: &[u8]) -> CasResult<(Vec<u8>, u16)> {
        if row.len() > MAX_INLINE_RECORD_SIZE {
            let ptr = LobManager::write_lob(bp, row)?;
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
        let last = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .last()
            .copied();

        let (rid, new_page) = {
            let mut bp = self.bp.lock().unwrap();
            let (payload, flags) = Self::encode_payload(&mut bp, &row)?;
            let mut placed = None;
            if let Some(pid) = last {
                if let Some(slot) = bp.insert_record_in_page(pid, &payload, flags)? {
                    placed = Some(RowId::new(pid, slot));
                }
            }
            match placed {
                Some(r) => (r, false),
                None => {
                    let pid = bp.allocate_page()?;
                    let mut page = Page::new(pid);
                    let slot_id = page.insert_record_with_flags(&payload, flags).ok_or_else(|| {
                        CasError::Storage("failed to insert record into newly allocated page".into())
                    })?;
                    bp.put(page, true)?;
                    (RowId::new(pid, slot_id), true)
                }
            }
        };

        if new_page {
            self.catalog.tables.get_mut(table).unwrap().pages.push(rid.page_id);
            // PERF: lista de paginas adiada: gravada 1x por commit (`commit_catalog`, antes do registro Commit do WAL),
            // pois o redo enderea linhas por (pagina, slot) e a pagina precisa estar listada apos uma queda.
            self.catalog_dirty = true;
        }
        self.bump(table);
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
        self.bump(table); // PERF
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
            let page = bp.get(pid)?;
            for (slot_id, raw, flags) in page.iter_records_with_slots_and_flags() {
                let row = Self::decode_payload(&mut bp, raw, flags)?;
                out.push((RowId::new(pid, slot_id), row));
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

    /// A recuperação precisa manter o slot referenciado pelos demais registros do WAL.
    pub fn restore_wal_row(&mut self, table: &str, rid: RowId, row: &[u8]) -> CasResult<()> {
        self.ensure_writable()?;
        let mut bp = self.bp.lock().unwrap();
        if rid.page_id >= bp.num_pages() {
            return Err(CasError::Storage(format!("Página do WAL ausente: {rid:?}")));
        }
        let old = bp.get(rid.page_id)?;
        if old.header.flags == PAGE_FLAG_LOB
            || old.has_delete_reservations()
            || self.catalog.tables.iter().any(|(name, t)| name != table && t.pages.contains(&rid.page_id))
        {
            return Err(CasError::Storage(format!("Página incompatível com a tabela do WAL: {rid:?}")));
        }
        let (payload, flags) = Self::encode_payload(&mut bp, row)?;
        let mut page = Page::new(rid.page_id);
        for slot in 0..=rid.slot_id.max(old.header.num_slots.saturating_sub(1)) {
            let previous = old.read_record_with_flags(slot);
            let (data, flags) = if slot == rid.slot_id {
                (payload.as_slice(), flags)
            } else if let Some((data, flags)) = &previous {
                (data.as_slice(), *flags)
            } else {
                (&[][..], 0)
            };
            if page.insert_record_with_flags(data, flags) != Some(slot) {
                return Err(CasError::Storage(format!("Sem espaço para restaurar {rid:?}")));
            }
            if slot != rid.slot_id && previous.is_none() {
                page.delete_record(slot);
            }
        }
        let meta = self.catalog.tables.get_mut(table).ok_or_else(|| CasError::NotFound(table.into()))?;
        bp.put(page, true)?;
        drop(bp);
        if !meta.pages.contains(&rid.page_id) {
            meta.pages.push(rid.page_id);
            self.catalog_dirty = true;
        }
        self.bump(table);
        Ok(())
    }

    pub fn update_row(&mut self, table: &str, rid: RowId, new_row: Vec<u8>) -> CasResult<RowId> {
        self.ensure_writable()?;
        let pages = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| CasError::NotFound(table.into()))?
            .pages
            .clone();

        let (new_rid, new_page) = {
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
            let (new_payload, new_flags) = Self::encode_payload(&mut bp, &new_row)?;
            let result = if page.update_record_with_flags(rid.slot_id, &new_payload, new_flags) {
                bp.put(page, true)?;
                (rid, false)
            } else {
                // A origem permanece intacta e residente até a inserção no destino.
                bp.get(rid.page_id)?;
                bp.pin(rid.page_id);
                let destination = (|| -> CasResult<_> {
                    for &pid in &pages {
                        if pid != rid.page_id {
                            if let Some(slot) = bp.insert_record_in_page(pid, &new_payload, new_flags)? {
                                return Ok((RowId::new(pid, slot), false));
                            }
                        }
                    }
                    let pid = bp.allocate_page()?;
                    let mut target = Page::new(pid);
                    let slot = target.insert_record_with_flags(&new_payload, new_flags)
                        .ok_or_else(|| CasError::Storage("failed to insert relocated row".into()))?;
                    bp.put(target, true)?;
                    Ok((RowId::new(pid, slot), true))
                })();
                bp.unpin(rid.page_id);
                let destination = destination?;
                page.delete_record(rid.slot_id);
                bp.put(page, true)?;
                destination
            };
            if let Some(ptr) = old_lob {
                let _ = LobManager::delete_lob(&mut bp, ptr);
            }
            result
        };
        if new_page {
            self.catalog.tables.get_mut(table).unwrap().pages.push(new_rid.page_id);
            self.catalog_dirty = true;
        }
        self.bump(table);
        Ok(new_rid)
    }

    pub fn delete_row(&mut self, table: &str, rid: RowId) -> CasResult<bool> {
        self.ensure_writable()?;
        if !self.catalog.tables.contains_key(table) {
            return Err(CasError::NotFound(table.into()));
        }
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
            bp.put(page, true)?;
            if let Some(ptr) = lob_ptr {
                let _ = LobManager::delete_lob(&mut bp, ptr);
            }
            drop(bp);
            self.bump(table); // PERF: sem flush por linha (durabilidade no commit)
        }
        Ok(deleted)
    }

    pub fn reserve_raft_delete(&mut self, txn: TxnId, table: &str, rid: RowId) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.catalog.tables.get(table).is_some_and(|meta| meta.pages.contains(&rid.page_id)) {
            return Err(CasError::Storage(format!("Página fora da tabela no DELETE Raft: {rid:?}")));
        }
        let mut bp = self.bp.lock().unwrap();
        let mut page = bp.get(rid.page_id)?;
        if !page.reserve_delete(rid.slot_id) {
            return Err(CasError::Storage(format!("Slot indisponível no DELETE Raft: {rid:?}")));
        }
        // Não liberar LOB: o ponteiro faz parte da imagem reservada.
        bp.put(page, true)?;
        drop(bp);
        self.delete_reservations.entry(txn).or_default().insert(rid);
        self.bump(table);
        Ok(())
    }

    pub fn restore_raft_delete(&mut self, txn: TxnId, table: &str, rid: RowId, before: &[u8]) -> CasResult<()> {
        self.ensure_writable()?;
        if !self.delete_reservations.get(&txn).is_some_and(|rows| rows.contains(&rid)) {
            return Err(Self::missing_delete_reservation(rid));
        }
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
        self.bump(table);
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
            bp.put(page, true)?;
            for ptr in lobs {
                LobManager::delete_lob(&mut bp, ptr)?;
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

        self.bump(table); // PERF
        self.catalog_dirty = false;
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
        let name = meta.name.clone();
        self.indexes.insert(name, BTreeIndex::new(meta));
        self.save_indexes()
    }

    pub fn drop_index(&mut self, name: &str) -> CasResult<()> {
        self.ensure_writable()?;
        if self.indexes.remove(name).is_none() {
            return Err(CasError::NotFound(name.into()));
        }
        self.save_indexes()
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

    pub fn index_seek(&self, index_name: &str, key: &[SqlValue]) -> CasResult<Vec<RowId>> {
        let idx = self
            .indexes
            .get(index_name)
            .ok_or_else(|| CasError::NotFound(index_name.into()))?;
        Ok(idx.seek_eq(key))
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
        Ok(idx.range_scan(min, max))
    }

    fn extract_index_key(meta: &IndexMeta, row_values: &[SqlValue]) -> CasResult<Vec<SqlValue>> {
        let mut key = Vec::with_capacity(meta.column_indices.len());
        for &col_idx in &meta.column_indices {
            let v = row_values.get(col_idx).ok_or_else(|| {
                CasError::Invalid(format!(
                    "column index {} out of bounds for index '{}'",
                    col_idx, meta.name
                ))
            })?;
            key.push(v.clone());
        }
        Ok(key)
    }

    // Durante o replay uma cópia posterior da mesma chave pode já estar em outra página.
    pub fn restore_wal_indexes(&mut self, table: &str, vals: &[SqlValue], rid: RowId) -> CasResult<()> {
        if self.indexes.values().any(|idx| idx.meta.table == table) {
            self.mark_indexes_dirty()?;
            for idx in self.indexes.values_mut().filter(|idx| idx.meta.table == table) {
                let key = Self::extract_index_key(&idx.meta, vals)?;
                idx.insert_unchecked(&key, rid)?;
            }
        }
        Ok(())
    }

    pub fn maintain_indexes_on_insert(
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

        // Pre-validate all unique constraints before mutating any index
        let mut prepared = Vec::with_capacity(idx_names.len());
        for name in &idx_names {
            let idx = self.indexes.get(name).unwrap();
            let key = Self::extract_index_key(&idx.meta, row_values)?;
            idx.check_unique_violation(&key, rid)?;
            prepared.push((name.clone(), key));
        }

        // PERF: indices ficam em memoria; indexes.json so e regravado em checkpoint()/Drop (antes: a cada linha).
        self.mark_indexes_dirty()?;
        for (name, key) in prepared {
            if let Some(idx) = self.indexes.get_mut(&name) {
                idx.insert(&key, rid)?;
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
                Self::extract_index_key(&idx.meta, row_values)?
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

    pub fn buffer_pool_stats(&self) -> BufferPoolStats {
        self.bp.lock().unwrap().stats()
    }

    pub fn checkpoint(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        self.bp.lock().unwrap().flush()?;
        self.save_catalog()?;
        self.catalog_dirty = false;
        if !self.indexes.is_empty() {
            self.save_indexes()?;
        }
        // PERF: heap e indices gravados e consistentes: o marcador de "indices defasados" pode sair.
        if self.indexes_dirty {
            let _ = std::fs::remove_file(self.data_dir.join("indexes.dirty"));
            self.indexes_dirty = false;
        }
        Ok(())
    }
}

impl Drop for StorageManager {
    fn drop(&mut self) {
        if self.recovery_required {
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
        assert!(old.contains(r#""format":2"#));
        std::fs::write(&path, old.replace(r#""format":2,"#, "")).unwrap();

        {
            let sm = StorageManager::open(dir.clone()).unwrap();
            assert_eq!(sm.index_seek("ix_at", &[SqlValue::DateTime(micros * 10)]).unwrap(), vec![rid]);
            assert!(sm.index_seek("ix_at", &[SqlValue::DateTime(micros)]).unwrap().is_empty());
        }
        // o fechamento regravou o arquivo no formato atual: a proxima abertura nao reconstroi de novo
        assert!(std::fs::read_to_string(&path).unwrap().contains(r#""format":2"#));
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
}
