use crate::page::{Page, PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Entrega o log antes de uma página suja ir ao arquivo de dados; com erro, a página não é gravada.
pub type PreWriteHook = Arc<dyn Fn() -> CasResult<()> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BufferPoolStats {
    pub capacity: usize,
    pub cached_pages: usize,
    pub dirty_pages: usize,
    pub pinned_pages: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

pub struct BufferPool {
    // PERF: fica aberto; abrir e fechar a cada pagina custava mais que a propria leitura ou gravacao.
    file: File,
    read_only: bool,
    capacity: usize,
    cache: HashMap<u64, Page>,
    order: VecDeque<u64>,
    dirty: HashSet<u64>,
    pin_counts: HashMap<u64, usize>,
    file_len_pages: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    // PERF: paginas escritas por eviccao sem fsync; o proximo flush() sincroniza o arquivo.
    unsynced: bool,
    // PERF: protocolo WAL — chamado antes de qualquer pagina suja ir ao arquivo de dados (o motor entrega o buffer do log).
    pre_write_hook: Option<PreWriteHook>,
    // Ligado pela primeira falha do log e nunca desligado: nenhuma página suja vai ao disco até reabrir.
    log_failed: Arc<AtomicBool>,
    snapshot: Weak<Mutex<SnapshotPages>>,
}

struct SnapshotPages {
    delta: File,
    pages: HashMap<u64, u64>,
    next_offset: u64,
    next_page: u64,
    end: u64,
    failure: Option<io::Error>,
}

impl SnapshotPages {
    fn check(&self) -> io::Result<()> {
        match &self.failure {
            Some(error) => Err(io::Error::new(error.kind(), format!("Captura Raft abandonada ao guardar página: {error}"))),
            None => Ok(()),
        }
    }
}

pub struct HeapSnapshot {
    source: File,
    pages: Arc<Mutex<SnapshotPages>>,
    len: u64,
}

impl HeapSnapshot {
    pub fn len_bytes(&self) -> u64 { self.len }

    pub fn write_to(self, output: &mut dyn Write) -> io::Result<()> {
        let mut source = self.source;
        let mut bytes = [0; PAGE_SIZE];
        for id in 0..self.len / PAGE_SIZE as u64 {
            {
                let mut pages = self.pages.lock().map_err(|_| io::Error::other("Captura de páginas indisponível."))?;
                pages.check()?;
                if let Some(offset) = pages.pages.remove(&id) {
                    pages.delta.seek(SeekFrom::Start(offset))?;
                    pages.delta.read_exact(&mut bytes)?;
                } else {
                    source.seek(SeekFrom::Start(id * PAGE_SIZE as u64))?;
                    source.read_exact(&mut bytes)?;
                }
                pages.next_page = id + 1;
            }
            let page = Page::from_bytes(&bytes, id);
            let result = if page.header.flags & crate::page::PAGE_FLAG_LOB != 0 {
                crate::LobManager::verify_lob_page(&page).map(|_| ())
            } else {
                page.validate_slots()
            };
            result.map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, format!("Heap Raft inválido na página {id}: {reason}")))?;
            output.write_all(&bytes)?;
        }
        self.pages.lock().map_err(|_| io::Error::other("Captura de páginas indisponível."))?.check()
    }
}

impl BufferPool {
    pub fn open(path: PathBuf, capacity: usize) -> CasResult<Self> {
        if !path.try_exists()? {
            File::create(&path)?;
        }
        Self::from_file(OpenOptions::new().read(true).write(true).open(&path)?, capacity, false)
    }

    pub(crate) fn open_read_only(path: PathBuf, capacity: usize) -> CasResult<Self> {
        Self::from_file(File::open(path)?, capacity, true)
    }

    fn from_file(file: File, capacity: usize, read_only: bool) -> CasResult<Self> {
        let file_len_pages = file.metadata()?.len() / PAGE_SIZE as u64;
        Ok(Self {
            file,
            read_only,
            capacity: capacity.max(1),
            cache: HashMap::new(),
            order: VecDeque::new(),
            dirty: HashSet::new(),
            pin_counts: HashMap::new(),
            file_len_pages,
            hits: 0,
            misses: 0,
            evictions: 0,
            unsynced: false,
            pre_write_hook: None,
            log_failed: Arc::default(),
            snapshot: Weak::new(),
        })
    }

    pub(crate) fn begin_snapshot(&mut self, path: &Path) -> io::Result<HeapSnapshot> {
        if self.snapshot.strong_count() != 0 || !self.dirty.is_empty() || self.unsynced {
            return Err(io::Error::other("O heap Raft exige checkpoint e uma única captura por vez."));
        }
        let source = File::open(path)?;
        let len = source.metadata()?.len();
        if !len.is_multiple_of(PAGE_SIZE as u64) || len / PAGE_SIZE as u64 != self.file_len_pages {
            return Err(io::Error::other("Tamanho do heap Raft inválido."));
        }
        let temporary = path.with_file_name(format!("snapshot-pages-{}.tmp", uuid::Uuid::new_v4()));
        let mut opts = OpenOptions::new();
        opts.create_new(true).read(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.access_mode(0xc001_0000).custom_flags(0x0400_0000); // GENERIC_READ | GENERIC_WRITE | DELETE; DELETE_ON_CLOSE.
        }
        let delta = opts.open(&temporary)?;
        #[cfg(unix)]
        std::fs::remove_file(temporary)?;
        let pages = Arc::new(Mutex::new(SnapshotPages { delta, pages: HashMap::new(), next_offset: 0, next_page: 0,
            end: self.file_len_pages, failure: None }));
        self.snapshot = Arc::downgrade(&pages);
        Ok(HeapSnapshot { source, pages, len })
    }

    fn preserve_snapshot_page(&self, id: u64) {
        let Some(snapshot) = self.snapshot.upgrade() else { return; };
        // Trava envenenada também invalida a leitura, sem interromper a escrita do banco.
        let Ok(mut pages) = snapshot.lock() else { return; };
        if pages.failure.is_some() || id < pages.next_page || id >= pages.end || pages.pages.contains_key(&id) { return; }
        let saved = (|| -> io::Result<()> {
            let mut source = &self.file;
            let mut bytes = [0; PAGE_SIZE];
            source.seek(SeekFrom::Start(id * PAGE_SIZE as u64))?;
            source.read_exact(&mut bytes)?;
            let offset = pages.next_offset;
            pages.delta.seek(SeekFrom::Start(offset))?;
            pages.delta.write_all(&bytes)?;
            pages.pages.insert(id, offset);
            pages.next_offset += PAGE_SIZE as u64;
            Ok(())
        })();
        if let Err(error) = saved { pages.failure = Some(error); }
    }

    pub fn set_pre_write_hook(&mut self, hook: PreWriteHook, log_failed: Arc<AtomicBool>) {
        self.pre_write_hook = Some(hook);
        self.log_failed = log_failed;
    }

    fn before_write(&self) -> CasResult<()> {
        if self.log_failed.load(Ordering::SeqCst) {
            return Err(CasError::Storage("Gravação suspensa: o log de transações falhou. Reinicie o motor para recuperar".into()));
        }
        match &self.pre_write_hook {
            Some(hook) => hook().inspect_err(|_| self.log_failed.store(true, Ordering::SeqCst)),
            None => Ok(()),
        }
    }

    fn touch_lru(&mut self, page_id: u64) {
        // PERF: insercoes sequenciais batem sempre na mesma pagina (ja e a mais recente).
        if self.order.back() == Some(&page_id) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|&id| id == page_id) {
            self.order.remove(pos);
        }
        self.order.push_back(page_id);
    }

    fn evict_one(&mut self) -> CasResult<()> {
        // Suspenso, só sai página limpa: a leitura continua enquanto houver uma.
        let failed = self.log_failed.load(Ordering::SeqCst);
        let victim_pos = self.order.iter().position(|id| {
            self.pin_counts.get(id).copied().unwrap_or(0) == 0 && !(failed && self.dirty.contains(id))
        });
        let Some(pos) = victim_pos else {
            // Suspenso e com o cache todo sujo: a leitura usa uma página além da capacidade, que é a próxima a sair.
            if failed {
                return Ok(());
            }
            return Err(CasError::Storage(
                "buffer pool exhausted: all cached pages are pinned".into(),
            ));
        };
        let ev = self.order[pos];
        if self.dirty.contains(&ev) {
            self.before_write()?;
            if let Some(p) = self.cache.get(&ev) {
                self.write_page_to_disk(ev, p)?;
                self.unsynced = true; // PERF: sem fsync por pagina; flush() sincroniza
            }
        }
        self.order.remove(pos);
        self.dirty.remove(&ev);
        self.cache.remove(&ev);
        self.evictions += 1;
        Ok(())
    }

    fn read_page_from_disk(&self, page_id: u64) -> CasResult<Page> {
        let mut f = &self.file;
        let file_len = f.metadata()?.len();
        let offset = page_id.saturating_mul(PAGE_SIZE as u64);
        if offset >= file_len {
            if self.read_only { return Err(CasError::Storage(format!("Página {page_id} ausente no snapshot."))); }
            return Ok(Page::new(page_id));
        }
        f.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; PAGE_SIZE];
        match f.read_exact(&mut buf) {
            Ok(()) => {
                let page = Page::from_bytes(&buf, page_id);
                if !page.verify_checksum() {
                    return Err(CasError::Storage(format!(
                        "corrupt page {}: CRC32 checksum mismatch",
                        page_id
                    )));
                }
                Ok(page)
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(CasError::Storage(
                format!("corrupt page {}: truncated page on disk", page_id),
            )),
            Err(e) => Err(e.into()),
        }
    }

    pub fn read_page_raw_for_verify(&self, page_id: u64) -> CasResult<Page> {
        if self.dirty.contains(&page_id) {
            if let Some(p) = self.cache.get(&page_id) {
                return Ok(p.clone());
            }
        }
        let mut f = &self.file;
        let offset = page_id.saturating_mul(PAGE_SIZE as u64);
        f.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; PAGE_SIZE];
        match f.read_exact(&mut buf) {
            Ok(()) => Ok(Page::from_bytes(&buf, page_id)),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(CasError::Storage(
                format!("truncated page {} on disk", page_id),
            )),
            Err(e) => Err(e.into()),
        }
    }

    pub fn pin(&mut self, page_id: u64) {
        *self.pin_counts.entry(page_id).or_insert(0) += 1;
    }

    pub fn unpin(&mut self, page_id: u64) {
        if let Some(count) = self.pin_counts.get_mut(&page_id) {
            if *count <= 1 {
                self.pin_counts.remove(&page_id);
            } else {
                *count -= 1;
            }
        }
    }

    pub fn is_pinned(&self, page_id: u64) -> bool {
        self.pin_counts.get(&page_id).copied().unwrap_or(0) > 0
    }

    pub fn pin_count(&self, page_id: u64) -> usize {
        self.pin_counts.get(&page_id).copied().unwrap_or(0)
    }

    pub fn get(&mut self, page_id: u64) -> CasResult<Page> {
        self.ensure_cached(page_id)?;
        Ok(self.cache.get(&page_id).unwrap().clone())
    }

    fn ensure_cached(&mut self, page_id: u64) -> CasResult<()> {
        if self.cache.contains_key(&page_id) {
            self.hits += 1;
            self.touch_lru(page_id);
            return Ok(());
        }
        self.misses += 1;
        if self.cache.len() >= self.capacity {
            self.evict_one()?;
        }
        let p = self.read_page_from_disk(page_id)?;
        self.cache.insert(page_id, p);
        self.order.push_back(page_id);
        Ok(())
    }

    /// PERF: insere o registro direto na pagina em cache, sem clonar os 8 KB. `None` = nao coube.
    pub fn insert_record_in_page(
        &mut self,
        page_id: u64,
        rec: &[u8],
        flags: u16,
    ) -> CasResult<Option<u16>> {
        self.ensure_cached(page_id)?;
        let slot = self
            .cache
            .get_mut(&page_id)
            .and_then(|p| p.insert_record_with_flags(rec, flags));
        if slot.is_some() {
            self.dirty.insert(page_id);
        }
        Ok(slot)
    }

    pub fn put(&mut self, page: Page, dirty: bool) -> CasResult<()> {
        let id = page.header.page_id;
        if !self.cache.contains_key(&id) && self.cache.len() >= self.capacity {
            self.evict_one()?;
        }
        self.cache.insert(id, page);
        self.touch_lru(id);
        if dirty {
            self.dirty.insert(id);
        }
        if id >= self.file_len_pages {
            self.file_len_pages = id + 1;
        }
        Ok(())
    }

    fn write_page_to_disk(&self, page_id: u64, page: &Page) -> CasResult<()> {
        self.preserve_snapshot_page(page_id);
        let mut f = &self.file;
        f.seek(SeekFrom::Start(page_id.saturating_mul(PAGE_SIZE as u64)))?;
        f.write_all(&page.data)?;
        f.flush()?;
        Ok(())
    }

    pub fn flush(&mut self) -> CasResult<()> {
        // PERF: sem paginas sujas e sem escrita pendente de fsync nao ha o que gravar (evita open+sync_all).
        if self.dirty.is_empty() && !self.unsynced {
            return Ok(());
        }
        if !self.dirty.is_empty() {
            self.before_write()?;
        }
        let mut ids: Vec<u64> = self.dirty.iter().copied().collect();
        ids.sort_unstable();
        let mut f = &self.file;
        for &id in &ids {
            if let Some(p) = self.cache.get(&id) {
                self.preserve_snapshot_page(id);
                f.seek(SeekFrom::Start(id.saturating_mul(PAGE_SIZE as u64)))?;
                f.write_all(&p.data)?;
            }
        }
        f.flush()?;
        f.sync_all()?;
        self.dirty.clear();
        self.unsynced = false;
        Ok(())
    }

    pub fn allocate_page(&mut self) -> CasResult<u64> {
        let id = self.file_len_pages;
        let empty = Page::new(id);
        let mut f = &self.file;
        f.seek(SeekFrom::Start(id.saturating_mul(PAGE_SIZE as u64)))?;
        f.write_all(&empty.data)?;
        f.flush()?;
        self.file_len_pages += 1;
        Ok(id)
    }

    pub(crate) fn allocate_page_reusing(&mut self, free: &mut std::collections::BTreeSet<u64>) -> CasResult<u64> {
        match free.pop_first() {
            Some(id) if id < self.file_len_pages => Ok(id),
            Some(id) => Err(CasError::Storage(format!("Página livre {id} além do fim do arquivo"))),
            None => self.allocate_page(),
        }
    }

    /// Garante `pages` páginas no arquivo. As que faltavam ficam zeradas, que é ilegível, e não vazias.
    pub fn extend(&mut self, pages: u64) -> CasResult<()> {
        let missing = self.file_len_pages;
        if pages > missing {
            let len = pages.checked_mul(PAGE_SIZE as u64).ok_or_else(|| io::Error::other("Tamanho do heap inválido."))?;
            // O arquivo pode conter uma cauda incompleta, mesmo se o contador de páginas for menor.
            if self.snapshot.strong_count() == 0 || len > self.file.metadata()?.len() { self.file.set_len(len)?; }
            self.file_len_pages = pages;
            self.cache.retain(|id, _| *id < missing);
            self.order.retain(|id| *id < missing);
        }
        Ok(())
    }

    pub fn num_pages(&self) -> u64 {
        self.file_len_pages
    }

    pub fn stats(&self) -> BufferPoolStats {
        BufferPoolStats {
            capacity: self.capacity,
            cached_pages: self.cache.len(),
            dirty_pages: self.dirty.len(),
            pinned_pages: self.pin_counts.values().filter(|&&c| c > 0).count(),
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn temp_db(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cassql_bp_{}_{}.db",
            name,
            uuid::Uuid::new_v4()
        ))
    }

    fn cleanup(p: &Path) {
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn falha_ao_guardar_pagina_abandona_captura_e_preserva_gravacao() {
        let path = temp_db("snapshot_delta");
        let mut bp = BufferPool::open(path.clone(), 1).unwrap();
        let id = bp.allocate_page().unwrap();
        let snapshot = bp.begin_snapshot(&path).unwrap();
        // Um arquivo somente leitura faz a escrita auxiliar falhar no SO, sem interferir no heap.
        snapshot.pages.lock().unwrap().delta = File::open(&path).unwrap();
        assert!(bp.insert_record_in_page(id, b"confirmada", 0).unwrap().is_some());
        bp.flush().unwrap();
        assert!(snapshot.write_to(&mut io::sink()).unwrap_err().to_string().contains("Captura Raft abandonada"));
        drop(bp);
        let mut reopened = BufferPool::open(path.clone(), 1).unwrap();
        assert_eq!(reopened.get(id).unwrap().iter_records(), vec![b"confirmada".to_vec()]);
        drop(reopened);
        cleanup(&path);
    }

    #[test]
    fn test_lru_eviction_and_stats() {
        let path = temp_db("lru");
        let mut bp = BufferPool::open(path.clone(), 2).unwrap();
        let p0 = bp.allocate_page().unwrap();
        let p1 = bp.allocate_page().unwrap();
        let p2 = bp.allocate_page().unwrap();

        let _ = bp.get(p0).unwrap(); // miss -> cache [0]
        let _ = bp.get(p1).unwrap(); // miss -> cache [0, 1]
        let _ = bp.get(p0).unwrap(); // hit  -> cache [1, 0] (0 is MRU)
        let _ = bp.get(p2).unwrap(); // miss -> evicts 1 -> cache [0, 2]

        let stats = bp.stats();
        assert_eq!(stats.capacity, 2);
        assert_eq!(stats.cached_pages, 2);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.evictions, 1);

        // Page 0 must still be a cache hit
        let _ = bp.get(p0).unwrap();
        assert_eq!(bp.stats().hits, 2);

        // Page 1 must be a miss (was evicted)
        let _ = bp.get(p1).unwrap();
        assert_eq!(bp.stats().misses, 4);

        cleanup(&path);
    }

    #[test]
    fn test_pin_prevents_eviction() {
        let path = temp_db("pin");
        let mut bp = BufferPool::open(path.clone(), 2).unwrap();
        let p0 = bp.allocate_page().unwrap();
        let p1 = bp.allocate_page().unwrap();
        let p2 = bp.allocate_page().unwrap();

        let _ = bp.get(p0).unwrap();
        bp.pin(p0);
        bp.pin(p0); // nested pin count = 2
        assert_eq!(bp.pin_count(p0), 2);
        assert_eq!(bp.stats().pinned_pages, 1);

        let _ = bp.get(p1).unwrap();
        // Now p0 is LRU, p1 is MRU, but p0 is pinned so p1 must be evicted instead!
        let _ = bp.get(p2).unwrap();
        assert_eq!(bp.stats().evictions, 1);
        // p0 must still be cached (hit)
        let hits_before = bp.stats().hits;
        let _ = bp.get(p0).unwrap();
        assert_eq!(bp.stats().hits, hits_before + 1);

        // Pin p2 as well: now all cached pages are pinned
        bp.pin(p2);
        assert_eq!(bp.stats().pinned_pages, 2);
        let err = bp.get(p1).unwrap_err();
        assert!(matches!(err, CasError::Storage(_)));

        // Unpin once keeps p0 pinned (refcount 1)
        bp.unpin(p0);
        assert!(bp.is_pinned(p0));
        // Unpin second time releases p0
        bp.unpin(p0);
        assert!(!bp.is_pinned(p0));
        assert!(bp.get(p1).is_ok());

        cleanup(&path);
    }

    #[test]
    fn test_checksum_verification_on_disk_corruption() {
        let path = temp_db("corrupt");
        {
            let mut bp = BufferPool::open(path.clone(), 4).unwrap();
            let pid = bp.allocate_page().unwrap();
            let mut page = Page::new(pid);
            page.insert_record(b"durable payload").unwrap();
            bp.put(page, true).unwrap();
            bp.flush().unwrap();
        }

        // Corrupt a payload byte on disk
        {
            let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start((PAGE_SIZE - 5) as u64)).unwrap();
            f.write_all(&[0xDE, 0xAD]).unwrap();
            f.sync_all().unwrap();
        }

        let mut bp = BufferPool::open(path.clone(), 4).unwrap();
        let err = bp.get(0).unwrap_err();
        assert!(matches!(err, CasError::Storage(_)));

        cleanup(&path);
    }

    #[test]
    fn test_dirty_and_cache_preserved_on_write_failure() {
        let path = temp_db("write_fail");
        let mut bp = BufferPool::open(path.clone(), 2).unwrap();
        let p0 = bp.allocate_page().unwrap();
        let p1 = bp.allocate_page().unwrap();

        let mut page0 = Page::new(p0);
        page0.insert_record(b"important-page-0").unwrap();
        let mut page1 = Page::new(p1);
        page1.insert_record(b"important-page-1").unwrap();

        bp.put(page0, true).unwrap();
        bp.put(page1, true).unwrap();
        assert_eq!(bp.stats().dirty_pages, 2);
        assert_eq!(bp.stats().cached_pages, 2);

        // Induce deterministic I/O write failure with a read-only handle
        let writable = std::mem::replace(&mut bp.file, File::open(&path).unwrap());

        // 1. flush() fails and preserves dirty flags
        assert!(bp.flush().is_err());
        assert_eq!(bp.stats().dirty_pages, 2);
        assert_eq!(bp.stats().cached_pages, 2);

        // 2. evict_one() via put() of a 3rd page fails and preserves cache, order, dirty flags, and eviction count
        let mut page2 = Page::new(2);
        page2.insert_record(b"page-2").unwrap();
        assert!(bp.put(page2, true).is_err());
        assert_eq!(bp.stats().dirty_pages, 2);
        assert_eq!(bp.stats().cached_pages, 2);
        assert_eq!(bp.stats().evictions, 0);

        // Page 0 must still be cached with its unsaved dirty record
        let cached0 = bp.get(p0).unwrap();
        assert_eq!(cached0.read_record(0).unwrap(), b"important-page-0");

        // Restore the writable handle and verify subsequent flush persists both dirty pages cleanly
        bp.file = writable;
        bp.flush().unwrap();
        assert_eq!(bp.stats().dirty_pages, 0);

        let mut reopened = BufferPool::open(path.clone(), 2).unwrap();
        assert_eq!(
            reopened.get(p0).unwrap().read_record(0).unwrap(),
            b"important-page-0"
        );
        assert_eq!(
            reopened.get(p1).unwrap().read_record(0).unwrap(),
            b"important-page-1"
        );

        cleanup(&path);
    }

    #[test]
    fn falha_do_log_nao_deixa_pagina_suja_ir_ao_disco() {
        let path = temp_db("log_falho");
        let mut bp = BufferPool::open(path.clone(), 2).unwrap();
        let (p0, p1) = (bp.allocate_page().unwrap(), bp.allocate_page().unwrap());
        let p2 = bp.allocate_page().unwrap();
        let mut page = Page::new(p0);
        page.insert_record(b"sem-log").unwrap();
        bp.put(page, true).unwrap();
        bp.get(p1).unwrap();
        let antes = std::fs::read(&path).unwrap();
        let failed = Arc::new(AtomicBool::new(false));
        bp.set_pre_write_hook(Arc::new(|| Err(CasError::Storage("log preso".into()))), failed.clone());

        assert!(bp.get(p2).is_err());
        assert!(failed.load(Ordering::SeqCst));
        // Depois da falha só a página limpa sai, mesmo que o log volte.
        bp.set_pre_write_hook(Arc::new(|| Ok(())), failed);
        bp.get(p2).unwrap();
        assert!(bp.flush().is_err());
        assert_eq!(bp.stats().dirty_pages, 1);
        // Com o cache todo sujo a leitura continua, e o excesso não passa de uma página.
        bp.put(Page::new(p2), true).unwrap();
        for _ in 0..3 {
            for page in [p1, p0, p2] { bp.get(page).unwrap(); }
        }
        assert_eq!((bp.stats().cached_pages, bp.stats().dirty_pages), (3, 2));
        assert_eq!(std::fs::read(&path).unwrap(), antes);
        cleanup(&path);
    }
}
