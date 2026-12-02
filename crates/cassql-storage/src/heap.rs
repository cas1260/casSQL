use crate::buffer_pool::BufferPool;
use crate::page::{Page, RowId};
use cassql_core::CasResult;

pub struct HeapTable {
    pub name: String,
    pub pages: Vec<u64>,
    pub bp: BufferPool,
}

impl HeapTable {
    pub fn create(name: String, bp: BufferPool, first_page: u64) -> Self {
        Self {
            name,
            pages: vec![first_page],
            bp,
        }
    }

    pub fn open(name: String, bp: BufferPool, pages: Vec<u64>) -> Self {
        Self { name, pages, bp }
    }

    pub fn insert(&mut self, rec: &[u8]) -> CasResult<()> {
        let _ = self.insert_returning_id(rec)?;
        Ok(())
    }

    pub fn insert_returning_id(&mut self, rec: &[u8]) -> CasResult<RowId> {
        for pid in self.pages.clone() {
            let mut page = self.bp.get(pid)?;
            if let Some(slot_id) = page.insert_record(rec) {
                self.bp.put(page, true)?;
                return Ok(RowId::new(pid, slot_id));
            }
        }
        let pid = self.bp.allocate_page()?;
        let mut page = Page::new(pid);
        let slot_id = page.insert_record(rec).ok_or_else(|| {
            cassql_core::CasError::Storage("record exceeds single page capacity".into())
        })?;
        self.bp.put(page, true)?;
        self.pages.push(pid);
        Ok(RowId::new(pid, slot_id))
    }

    pub fn scan(&mut self) -> CasResult<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        for pid in self.pages.clone() {
            let page = self.bp.get(pid)?;
            out.extend(page.iter_records());
        }
        Ok(out)
    }

    pub fn scan_with_ids(&mut self) -> CasResult<Vec<(RowId, Vec<u8>)>> {
        let mut out = Vec::new();
        for pid in self.pages.clone() {
            let page = self.bp.get(pid)?;
            for (slot_id, rec) in page.iter_records_with_slots() {
                out.push((RowId::new(pid, slot_id), rec));
            }
        }
        Ok(out)
    }

    pub fn get(&mut self, rid: RowId) -> CasResult<Option<Vec<u8>>> {
        let page = self.bp.get(rid.page_id)?;
        Ok(page.read_record(rid.slot_id))
    }

    pub fn delete(&mut self, rid: RowId) -> CasResult<bool> {
        let mut page = self.bp.get(rid.page_id)?;
        let deleted = page.delete_record(rid.slot_id);
        if deleted {
            self.bp.put(page, true)?;
        }
        Ok(deleted)
    }

    pub fn checkpoint(&mut self) -> CasResult<()> {
        self.bp.flush()
    }
}
