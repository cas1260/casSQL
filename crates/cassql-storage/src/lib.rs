pub mod btree;
pub mod buffer_pool;
pub mod heap;
pub mod lob;
pub mod manager;
pub mod page;

pub use btree::{encode_key, encode_sql_value, BTreeIndex, IndexKind, IndexMeta};
pub use buffer_pool::{BufferPool, BufferPoolStats, HeapSnapshot};
pub use heap::HeapTable;
pub use lob::{LobManager, LobPointer, MAX_INLINE_RECORD_SIZE};
pub use manager::{readable, HeapIndex, IntegrityReport, PageCorruption, StorageManager};
pub use page::{Page, PageHeader, RowId, Slot, PAGE_SIZE};

use cassql_core::CasResult;

#[derive(Debug, Clone)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
}

#[derive(Debug, Clone)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub pages: Vec<u64>,
}

pub trait StorageEngine: Send + Sync {
    fn create_table(&mut self, def: TableDef) -> CasResult<()>;
    fn drop_table(&mut self, name: &str) -> CasResult<()>;
    fn insert_row(&mut self, table: &str, row: Vec<u8>) -> CasResult<()>;
    fn scan_rows(&self, table: &str) -> CasResult<Vec<Vec<u8>>>;
    fn checkpoint(&mut self) -> CasResult<()>;
}
