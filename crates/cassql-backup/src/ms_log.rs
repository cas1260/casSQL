//! Recovery of the transaction log embedded in a SQL Server full backup.

use crate::msbak::{ExpandedBackup, Lsn, MsBackup, MsBackupSet, FILE_DATA};
use crate::sql_page::{compute_sql_page_checksum, SqlPage, PAGE_FLAG_CHECKSUM, PAGE_FLAG_TORN_PAGE, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};

const SECTOR: usize = 512;
const MAX_BLOCK: usize = 60 * 1024;
const ZERO_LSN: Lsn = (0, 0, 0);
const PAGE_HEADER: usize = 96;
const PAGE_CACHE_LIMIT: usize = 128;
const MAX_CHANGED_PAGES: usize = 1 << 20;
const MAX_OPEN_TRANSACTIONS: usize = 1 << 16;
const JOURNAL_HEADER: usize = 20;
const MAX_GHOSTS: usize = 1 << 20;
/// Pointer to the previous version (8 bytes) and transaction number (6), at the end of a versioned row.
const VERSION_TAG: usize = 14;
const MIN_HEAP_ROW: usize = 9;
const GAM_INTERVAL: u32 = 511_232;
/// What to do with a backup whose log is needed and could not be applied.
pub(crate) const REMEDY: &str = "Back up the database again while nothing is changing it, or restore WITH CONTINUE_AFTER_ERROR to import the pages as they are, knowing that committed changes may be missing and rows of unfinished transactions may be present.";
type Page = [u8; SQL_PAGE_SIZE];
type PageId = (u16, u32);

const REFUSED: &str = "The transaction log of the SQL Server backup cannot be recovered: ";

pub(crate) fn invalid(reason: impl fmt::Display) -> CasError {
    CasError::Sql { number: 3013, message: format!("{REFUSED}{reason}.") }
}

fn display_lsn((vlf, block, slot): Lsn) -> impl fmt::Display {
    format!("{vlf:08x}:{block:08x}:{slot:04x}")
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn dword(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn lsn(bytes: &[u8], at: usize) -> Option<Lsn> {
    Some((dword(bytes, at)?, dword(bytes, at + 4)?, word(bytes, at + 8)?))
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

#[derive(Clone, Copy)]
struct Record<'a> {
    lsn: Lsn,
    bytes: &'a [u8],
}

impl<'a> Record<'a> {
    fn new(lsn: Lsn, bytes: &'a [u8]) -> CasResult<Self> {
        if bytes.len() < 24 || bytes[0..2] != [0, 0] {
            return Err(invalid(format!("invalid record at LSN {}", display_lsn(lsn))));
        }
        Ok(Self { lsn, bytes })
    }

    fn kind(self) -> (u8, u8) {
        (self.bytes[22], self.bytes[23])
    }

    fn tx(self) -> [u8; 6] {
        let mut tx = [0; 6];
        tx.copy_from_slice(&self.bytes[16..22]);
        tx
    }

    fn previous(self) -> Lsn {
        lsn(self.bytes, 4).unwrap_or(ZERO_LSN)
    }

    fn page(self) -> Option<PageId> {
        Some((word(self.bytes, 28)?, dword(self.bytes, 24)?))
    }

    fn page_error(self, reason: &str) -> CasError {
        let id = self.page().map_or_else(|| "?".into(), |(file, page)| format!("{file}:{page}"));
        let allocation = dword(self.bytes, 32).unwrap_or_default();
        self.error(&format!("page {id}, allocation unit {allocation:#x}: {reason}"))
    }

    fn error(self, reason: &str) -> CasError {
        let (op, context) = self.kind();
        invalid(format!("{} ({op:#04x}), context {context:#04x}, LSN {}: {reason}", operation_name(op), display_lsn(self.lsn)))
    }
}

fn operation_name(op: u8) -> &'static str {
    match op {
        0x01 => "LOP_FORMAT_PAGE",
        0x02 => "LOP_INSERT_ROWS",
        0x03 => "LOP_DELETE_ROWS",
        0x04 => "LOP_MODIFY_ROW",
        0x05 => "LOP_MODIFY_HEADER",
        0x06 => "LOP_MODIFY_COLUMNS",
        0x07 => "LOP_SET_BITS",
        0x0a => "LOP_SET_FREE_SPACE",
        0x0b => "LOP_DELETE_SPLIT",
        0x0d => "LOP_EXPUNGE_ROWS",
        0x11 => "LOP_CLEAR_GAM_BITS",
        0x12 => "LOP_COUNT_DELTA",
        0x13 => "LOP_ROOT_CHANGE",
        0x14 => "LOP_COMPRESSION_INFO",
        0x16 => "LOP_INSYSXACT",
        0x80 => "LOP_BEGIN_XACT",
        0x81 => "LOP_COMMIT_XACT",
        0x82 => "LOP_ABORT_XACT",
        0x83 => "LOP_PREP_XACT",
        0x84 => "LOP_MARK_SAVEPOINT",
        0x89 => "LOP_HOBT_DDL",
        0x8c => "LOP_HOBT_DELTA",
        0x8d => "LOP_LOCK_XACT",
        0x8f => "LOP_MIGRATE_LOCKS",
        0x95 => "LOP_COPY_VERSION_INFO",
        0x96 => "LOP_BEGIN_CKPT",
        0x98 => "LOP_XACT_CKPT",
        0x99 => "LOP_END_CKPT",
        0xb0 => "LOP_CREATE_ALLOCCHAIN",
        0xd3 => "LOP_SHRINK_NOOP",
        0xdd => "LOP_INVALIDATE_CACHE",
        0xe6 => "LOP_HK, of memory-optimized tables",
        _ => "unknown operation",
    }
}

/// What is known about the log of a version. `replay`: the records were also proven when applied;
/// without it the log is only read, to decide whether it has to be applied.
#[derive(Clone, Copy)]
struct LogFormat {
    record_start: usize,
    block_version: u8,
    replay: bool,
}

/// The only place that lists the supported versions: `(software, internal database version)`.
fn log_format(set: &MsBackupSet) -> CasResult<LogFormat> {
    match (set.software_major, set.db_version) {
        (13, 852) => Ok(LogFormat { record_start: 48, block_version: 5, replay: true }),
        // 2012, 2014 and 2017: only idle backups were available, so nothing was ever applied.
        (11, 706) | (12, 782) | (14, 869) => Ok(LogFormat { record_start: 48, block_version: 5, replay: false }),
        (15, 904) | (16, 957) | (17, 998) => Ok(LogFormat { record_start: 72, block_version: 6, replay: true }),
        (major, version) => Err(invalid(format!("the log format of database version {version} (SQL Server {major}) was never verified"))),
    }
}

struct LogScanner {
    format: LogFormat,
    first: Lsn,
    end: Lsn,
    next: Option<(Lsn, usize)>,
    first_seen: bool,
    block: Vec<u8>,
}

/// Prova que a imagem já pode ser importada sem replay. Operações desconhecidas
/// exigem recuperação: o LSN de uma página não prova o estado da transação.
pub(crate) fn check_without_replay(backup: &MsBackup, set: &MsBackupSet) -> CasResult<()> {
    let mut scanner = LogScanner::new(set)?;
    let (mut begin, mut end) = (false, false);
    let mut pending = None;
    let mut transaction = None;
    let scanned = backup.for_each_stream(set, b"MQTL", |_, len, stream| scanner.stream(len, stream, |record| {
        let prefix = word(record.bytes, 2);
        let size = record.bytes.len();
        let harmless = record.tx() == [0; 6] && match record.kind() {
            (0x96, 0) if prefix == Some(96) && size == 96 => {
                begin |= record.lsn == set.checkpoint_lsn;
                true
            }
            (0x98, 0x17) => prefix == Some(24) && matches!(size, 28 | 32),
            (0x99, 0) if prefix == Some(136) && matches!(size, 136 | 144) => {
                end |= begin && record.previous() == set.checkpoint_lsn;
                true
            }
            // O mapa diferencial descreve extents para backups futuros; o
            // leitor usa PFS/IAM para alocação.
            (0x07 | 0x11, 0x18) => record.is_differential_map(),
            _ => false,
        };
        if !harmless {
            let reason = "the backup was taken while the database was being changed, and this record has to be applied before the import";
            if matches!(record.kind(), (0x80..=0x83, 0)) {
                transaction.get_or_insert_with(|| record.error(reason));
            } else {
                pending.get_or_insert_with(|| if record.has_page_header() { record.page_error(reason) } else { record.error(reason) });
            }
        }
        Ok(())
    }));
    let pending = pending.or(transaction);
    if let Err(error) = scanned.and_then(|()| scanner.finish()) {
        return Err(match (pending, error) {
            (Some(CasError::Sql { number, message }), CasError::Sql { message: other, .. }) => {
                let other = other.strip_prefix(REFUSED).unwrap_or(&other);
                CasError::Sql { number, message: format!("{message} The log could not be read to the end either: {other}") }
            }
            (_, error) => error,
        });
    }
    if let Some(error) = pending { return Err(error); }
    if !end { return Err(invalid(format!("incomplete checkpoint at LSN {}", display_lsn(set.checkpoint_lsn)))); }
    Ok(())
}

impl LogScanner {
    fn new(set: &MsBackupSet) -> CasResult<Self> {
        let (format, first, end) = (log_format(set)?, set.first_lsn, set.last_lsn);
        if first.0 == 0 || first.2 == 0 || first >= end || end.2 != 1 {
            return Err(invalid(format!("unrecognized LSN range: {} to {}", display_lsn(first), display_lsn(end))));
        }
        Ok(Self { format, first, end, next: None, first_seen: false, block: vec![0; MAX_BLOCK] })
    }

    fn stream(&mut self, mut remaining: u64, src: &mut dyn Read, mut visit: impl FnMut(Record<'_>) -> CasResult<()>) -> CasResult<()> {
        let bad = || invalid("invalid or truncated MQTL framing");
        let mut prefix = [0; 2];
        if remaining < 2 || !(remaining - 2).is_multiple_of(SECTOR as u64) || src.read_exact(&mut prefix).is_err() || prefix != [0; 2] {
            return Err(bad());
        }
        remaining -= 2;
        let whole = remaining;
        while remaining > 0 {
            let block = &mut self.block;
            src.read_exact(&mut block[..SECTOR]).map_err(|_| bad())?;
            if block[..SECTOR].iter().all(|&b| b == 0) {
                for _ in 1..remaining / SECTOR as u64 {
                    src.read_exact(&mut block[..SECTOR]).map_err(|_| bad())?;
                    if block[..SECTOR].iter().any(|&b| b != 0) {
                        return Err(bad());
                    }
                }
                break;
            }
            let start = lsn(block, 12).filter(|&(vlf, _, slot)| vlf != 0 && slot == 1).ok_or_else(bad)?;
            let bad_block = |why| invalid(format!("block at LSN {}: {why}", display_lsn(start)));
            let size = usize::from(word(block, 6).ok_or_else(bad)?);
            let count = usize::from(word(block, 2).ok_or_else(bad)?);
            let end = usize::from(word(block, 4).ok_or_else(bad)?);
            let previous = usize::from(word(block, 10).ok_or_else(bad)?);
            let format = dword(block, 20).ok_or_else(bad)?;
            if word(block, 8) == Some(7) {
                // Not an error that CONTINUE_AFTER_ERROR may skip: the pages are encrypted too.
                return Err(CasError::NotImplemented(crate::msbak::TDE.into()));
            }
            if block[1] != 0 || word(block, 8) != Some(3) || format != 1 ||
                !(SECTOR..=MAX_BLOCK).contains(&size) || !size.is_multiple_of(SECTOR) || size as u64 > remaining ||
                end > size - size / SECTOR
            {
                return Err(bad_block("unrecognized size, version or flags"));
            }
            // A virtual log file has a stream of its own, and its first block, after the 8 KB header, is
            // number 0x10. Every block names the size of the one before it, also across files.
            let follows = |expected: Lsn| start == expected || remaining == whole && expected.0.checked_add(1) == Some(start.0) && start.1 == 0x10;
            if self.next.is_some_and(|(expected, size)| previous != size || !follows(expected)) {
                return Err(bad_block("the log is not continuous"));
            }
            if start >= self.end {
                return Err(bad_block("block outside FirstLSN..LastLSN"));
            }
            src.read_exact(&mut block[SECTOR..size]).map_err(|_| bad_block("truncated block"))?;
            let block = &mut block[..size];
            let parity = block[0] & 0xc0;
            if !matches!(parity, 0x40 | 0x80) {
                return Err(bad_block("invalid parity"));
            }
            let sectors = size / SECTOR;
            for index in 0..sectors {
                let flags = (if index == 0 { 0x10 } else { 0 }) | (if index + 1 == sectors { 0x08 } else { 0 });
                if block[index * SECTOR] != (parity | flags) {
                    return Err(bad_block("invalid sector parity or position"));
                }
                block[index * SECTOR] = block[size - 1 - index];
            }
            if block[0] != self.format.block_version {
                return Err(bad_block("unsupported block version"));
            }
            if count == 0 && !(self.format.record_start == 48 && word(block, 28) == Some(20) && end == size - 128) {
                return Err(bad_block("unrecognized block without records"));
            }
            let table = end.checked_sub(count * 2).filter(|&at| at >= self.format.record_start + 24).ok_or_else(|| bad_block("invalid record table"))?;
            let mut at = self.format.record_start;
            for index in 0..count {
                let off = |index| word(block, end - (index + 1) * 2).map(usize::from);
                let next = if index + 1 == count { Some(table) } else { off(index + 1) };
                let next = next.filter(|&n| n >= at + 24 && n <= table && n.is_multiple_of(4))
                    .filter(|_| off(index) == Some(at)).ok_or_else(|| bad_block("invalid record offset"))?;
                let current = (start.0, start.1, (index + 1) as u16);
                if current >= self.first {
                    if !self.first_seen && current != self.first {
                        return Err(bad_block("FirstLSN ausente"));
                    }
                    self.first_seen = true;
                    visit(Record::new(current, &block[at..next])?)?;
                }
                at = next;
            }
            let next = start.1.checked_add(sectors as u32).ok_or_else(|| bad_block("LSN out of range"))?;
            self.next = Some(((start.0, next, 1), size));
            remaining -= size as u64;
        }
        Ok(())
    }

    fn finish(&self) -> CasResult<()> {
        if !self.first_seen || self.next.is_none_or(|(next, _)| next != self.end) {
            return Err(invalid(format!("MQTL does not cover LSN {} to {}", display_lsn(self.first), display_lsn(self.end))));
        }
        Ok(())
    }
}

enum ChangedPage {
    Memory(Box<Page>),
    Disk(u64),
}

#[derive(Default)]
pub(crate) struct RecoveredPages {
    pages: BTreeMap<PageId, ChangedPage>,
    disk: Option<ExpandedBackup>,
    disk_len: u64,
    /// Allocation units met in the log: whether each one is a nonclustered index.
    units: HashMap<Unit, bool>,
}

impl RecoveredPages {
    pub(crate) fn read(&mut self, file: u16, page: u32, dst: &mut [u8]) -> CasResult<bool> {
        let Some(mut page) = self.get((file, page))? else { return Ok(false) };
        if dst.len() != SQL_PAGE_SIZE {
            return Err(invalid("page buffer of invalid size"));
        }
        let flags = word(&page, 4).unwrap_or_default() & !PAGE_FLAG_TORN_PAGE;
        set_word(&mut page, 4, flags | PAGE_FLAG_CHECKSUM);
        let checksum = compute_sql_page_checksum(&page);
        page[60..64].copy_from_slice(&checksum.to_le_bytes());
        dst.copy_from_slice(&page);
        Ok(true)
    }

    pub(crate) fn last_page(&self, file: u16) -> Option<u32> {
        self.pages.range((file, 0)..=(file, u32::MAX)).next_back().map(|(&(_, page), _)| page)
    }

    /// Whether changes of the allocation unit `(m_objId, m_indexId)` were left out as those of a
    /// nonclustered index. The reader must not take rows from it.
    pub(crate) fn skipped(&self, unit: (u32, u16)) -> bool {
        self.units.get(&unit) == Some(&true)
    }

    fn get(&mut self, id: PageId) -> CasResult<Option<Page>> {
        Ok(Some(match self.pages.get(&id) {
            None => return Ok(None),
            Some(ChangedPage::Memory(page)) => **page,
            Some(ChangedPage::Disk(offset)) => {
                let file = &mut self.disk.as_mut().ok_or_else(|| invalid("missing file of recovered pages"))?.file;
                let mut page = [0; SQL_PAGE_SIZE];
                file.seek(SeekFrom::Start(*offset))?;
                file.read_exact(&mut page)?;
                page
            }
        }))
    }

    fn write(&mut self, backup: &MsBackup, id: PageId, page: Page) -> CasResult<()> {
        let len = self.pages.len();
        let offset = match self.pages.get_mut(&id) {
            Some(ChangedPage::Memory(old)) => {
                **old = page;
                return Ok(());
            }
            Some(ChangedPage::Disk(offset)) => *offset,
            None if len < PAGE_CACHE_LIMIT => {
                self.pages.insert(id, ChangedPage::Memory(Box::new(page)));
                return Ok(());
            }
            None if len >= MAX_CHANGED_PAGES => return Err(invalid("too many recovered pages")),
            None => {
                self.pages.insert(id, ChangedPage::Disk(self.disk_len));
                self.disk_len += SQL_PAGE_SIZE as u64;
                self.disk_len - SQL_PAGE_SIZE as u64
            }
        };
        if self.disk.is_none() {
            self.disk = Some(backup.recovery_scratch()?);
        }
        let file = &mut self.disk.as_mut().ok_or_else(|| invalid("missing file of recovered pages"))?.file;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&page)?;
        Ok(())
    }
}

type ReadPage<'a> = dyn FnMut(u16, u32, &mut Page) -> CasResult<bool> + 'a;

/// Recovers pages before the MDF reader reads allocation maps or the catalog.
pub(crate) fn recover(backup: &MsBackup, set: &MsBackupSet, mut read_page: impl FnMut(u16, u32, &mut Page) -> CasResult<bool>) -> CasResult<RecoveredPages> {
    if set.kind != 'D' || !(set.first_lsn..set.last_lsn).contains(&set.checkpoint_lsn) {
        return Err(invalid("only a full backup with its checkpoint inside the log range is supported"));
    }
    let mut scanner = LogScanner::new(set)?;
    if !scanner.format.replay {
        return Err(invalid(format!("the log of database version {} can be read, but applying it was never verified", set.db_version)));
    }
    let mut recovery = Recovery {
        backup,
        set,
        checkpoint_seen: false,
        checkpoint_end_seen: false,
        transactions: HashMap::new(),
        journal: None,
        journal_len: 0,
        pages: RecoveredPages::default(),
        ghosts: HashMap::new(),
        read_page: &mut read_page,
    };
    backup.for_each_stream(set, b"MQTL", |_, len, stream| scanner.stream(len, stream, |record| recovery.redo(record)))?;
    scanner.finish()?;
    if !recovery.checkpoint_seen || !recovery.checkpoint_end_seen {
        return Err(invalid(format!("incomplete checkpoint at LSN {}", display_lsn(set.checkpoint_lsn))));
    }
    recovery.undo()?;
    Ok(recovery.pages)
}

struct Transaction {
    begin: Lsn,
    /// Last record written, and the next one to undo when a rollback already compensated the rest.
    latest: Lsn,
    undo_next: Lsn,
    /// Newest record in the journal that still has to be undone if the transaction never ends.
    undo: Option<(Lsn, u64)>,
    prepared: bool,
}

struct Recovery<'a> {
    backup: &'a MsBackup,
    set: &'a MsBackupSet,
    checkpoint_seen: bool,
    checkpoint_end_seen: bool,
    transactions: HashMap<[u8; 6], Transaction>,
    journal: Option<ExpandedBackup>,
    journal_len: u64,
    pages: RecoveredPages,
    /// Lock hash of the key of the rows deleted in the log, by the fingerprint of the row.
    ghosts: HashMap<u64, [u8; 6]>,
    read_page: &'a mut ReadPage<'a>,
}

impl Recovery<'_> {
    fn redo(&mut self, record: Record<'_>) -> CasResult<()> {
        let (tx, kind) = (record.tx(), record.kind());
        let system = tx == [0; 6];
        let (length, size) = (word(record.bytes, 2), record.bytes.len());
        if record.lsn == self.set.checkpoint_lsn {
            if kind != (0x96, 0) {
                return Err(record.error("the checkpoint LSN is not a LOP_BEGIN_CKPT"));
            }
            self.checkpoint_seen = true;
        }
        match kind {
            (0x96, 0) if system && length == Some(96) && size == 96 => return Ok(()),
            (0x98, 0x17) if system && length == Some(24) && matches!(size, 28 | 32) => return Ok(()),
            (0x98, 0) if system => return self.active_checkpoint(record),
            (0x99, 0) if system && length == Some(136) && matches!(size, 136 | 144) => {
                self.checkpoint_end_seen |= record.previous() == self.set.checkpoint_lsn && self.checkpoint_seen;
                return Ok(());
            }
            (0x80, 0) if !system && record.previous() == ZERO_LSN && length == Some(76) && size >= 76 => {
                if self.transactions.contains_key(&tx) || self.transactions.len() >= MAX_OPEN_TRANSACTIONS {
                    return Err(record.error("duplicate transaction or too many open transactions"));
                }
                self.transactions.insert(tx, Transaction { begin: record.lsn, latest: record.lsn, undo_next: record.lsn, undo: None, prepared: false });
                return Ok(());
            }
            (0x81 | 0x82, 0) if !system && length == Some(80) && size >= 80 => {
                let transaction = self.transactions.remove(&tx).ok_or_else(|| record.error("end of a transaction that never started"))?;
                if transaction.begin != record.previous() || lsn(record.bytes, 32) != Some(transaction.begin) {
                    return Err(record.error("invalid chain at the end of the transaction"));
                }
                if let (0x82, Some((pending, _))) = (kind.0, transaction.undo) {
                    return Err(record.error(&format!("rollback without compensating record {}", display_lsn(pending))));
                }
                return Ok(());
            }
            _ => {}
        }

        let compensation = word(record.bytes, 14).unwrap_or_default() & 1 != 0;
        let mut undone = Vec::new();
        if !system {
            let transaction = self.transactions.get_mut(&tx).ok_or_else(|| record.error("the transaction started before the log in the backup"))?;
            let previous = record.previous();
            if compensation {
                // A compensation record points at the next record to undo.
                if previous > transaction.undo_next { return Err(record.error("invalid compensation chain")); }
                transaction.undo_next = previous;
                transaction.latest = record.lsn;
                let mut undo = transaction.undo;
                while let Some((_, offset)) = undo.filter(|&(lsn, _)| lsn > previous) {
                    let entry = self.journal_entry(offset, record)?;
                    (undone, undo) = (entry.0, entry.1);
                }
                if let Some(transaction) = self.transactions.get_mut(&tx) { transaction.undo = undo; }
            } else {
                if previous != transaction.latest && previous != transaction.undo_next {
                    return Err(record.error("broken transaction chain"));
                }
                (transaction.latest, transaction.undo_next) = (record.lsn, record.lsn);
                transaction.prepared |= kind == (0x83, 0);
            }
        }
        if record.changes_no_page() { return Ok(()); }
        if kind == (3, 0x13) && !compensation { self.remember_ghost(record); }
        if !record.has_page_header() {
            return Err(record.error("unsupported operation or format"));
        }

        let id = self.page_id(record)?;
        let mut page = match self.load(id)? {
            Some(page) => page,
            // An extent allocated after its place was copied: only a format gives the page a content.
            None if kind.0 == 1 => [0; SQL_PAGE_SIZE],
            None => return Err(record.page_error("the page is not in the backup and no LOP_FORMAT_PAGE precedes the record")),
        };
        let page_lsn = lsn(&page, 40).unwrap_or(ZERO_LSN);
        let irrelevant = kind.0 != 1 && self.is_nonclustered(record, &page)?;
        if record.lsn > page_lsn && !irrelevant {
            // Every page record names the previous change of the page: a mismatch means that some
            // change was not applied. Formatting starts over; the PFS bits below are set without
            // the exclusive latch, so two of them may name the same predecessor.
            if kind.0 != 1 && lsn(record.bytes, 36) != Some(page_lsn) && !matches!(kind, (0x07 | 0x0a, 0x0b)) {
                return Err(record.page_error(&format!("the page is at LSN {}, which is not the one before this record", display_lsn(page_lsn))));
            }
            if kind.0 != 1 && matches!(page[1], 1..=4 | 19) && record.unit() != unit_of(&page) {
                return Err(record.page_error("the page belongs to another allocation unit"));
            }
            // The undo of an insert carries no image: the row to remove is the one inserted.
            if compensation && kind.0 == 3 && !same_inserted_row(record, &page, &undone).unwrap_or(false) {
                return Err(record.page_error("the row to remove is not the one the transaction inserted"));
            }
            if kind == (2, 2) && !compensation { self.reuse_ghost(record, &mut page); }
            apply(record, &mut page, compensation).ok_or_else(|| record.page_error("unsupported format, or the page does not match the image before the change"))?;
            set_lsn(&mut page, record.lsn);
            self.pages.write(self.backup, id, page)?;
            if kind.0 == 1 { self.is_nonclustered(record, &page)?; }
        }
        if !system && !compensation && !irrelevant && !matches!(kind.0, 0x12 | 0x14 | 0x16) {
            self.add_undo(record)?;
        }
        Ok(())
    }

    /// Whether the record only concerns a nonclustered index, which the import rebuilds instead of
    /// reading. The proof is the allocation unit. A system table numbers its indexes in `m_indexId`: 0 and 1
    /// are the heap and the clustered index. In the other units (256 and up) the leaf pages tell: index
    /// pages (type 2, level 0) in a nonclustered index, data (1) or text (3, 4) in the others. A unit
    /// seen with both is refused, and so is, by the reader, a skipped unit that the catalog gives to a table.
    fn is_nonclustered(&mut self, record: Record<'_>, page: &Page) -> CasResult<bool> {
        let unit = record.unit();
        if unit_of(page) != unit || !matches!(page[1], 1..=4) { return Ok(false); }
        if unit.1 < 0xff { return Ok(page[1] == 2 && unit.1 >= 2); }
        if page[3] == 0 {
            let nonclustered = page[1] == 2;
            if *self.pages.units.entry(unit).or_insert(nonclustered) != nonclustered {
                return Err(record.page_error("allocation unit with both data and index pages at the leaf level"));
            }
        }
        Ok(page[1] == 2 && self.pages.units.get(&unit) == Some(&true))
    }

    /// Keeps the lock hash of the key of a deleted row, by the content of the row.
    fn remember_ghost(&mut self, record: Record<'_>) {
        let Some(parts) = segments(record.bytes) else { return };
        if let (Some(row), Some(hash)) = (parts.first(), parts.get(1).copied().and_then(key_hash)) {
            if self.ghosts.len() >= MAX_GHOSTS { self.ghosts.clear(); }
            self.ghosts.insert(fingerprint(row), hash);
        }
    }

    /// A row takes the slot of a deleted one with the same key, which the record does not say: the lock
    /// hashes of the two keys tell. Unknown hashes leave the ghost there; if that is wrong, the slots no
    /// longer match the next records of the page and the images they carry refuse the backup.
    fn reuse_ghost(&self, record: Record<'_>, page: &mut Page) {
        let slot = usize::from(word(record.bytes, 30).unwrap_or(u16::MAX));
        let Some(parts) = segments(record.bytes).filter(|parts| parts.len() == 3) else { return };
        let reused = logical(page, slot).filter(|row| is_ghost(page, row)).and_then(|row| self.ghosts.get(&fingerprint(&row)));
        if reused.is_some() && reused.copied() == key_hash(parts[2]) && remove_rows(page, slot..slot + 1, true).is_some() {
            let ghosts = word(page, 58).unwrap_or_default().saturating_sub(1);
            set_word(page, 58, ghosts);
        }
    }

    fn active_checkpoint(&self, record: Record<'_>) -> CasResult<()> {
        let bad = || record.error("unsupported transaction list in the checkpoint");
        let size = usize::from(word(record.bytes, 26).ok_or_else(bad)?);
        let entries = record.bytes.get(28..28 + size).filter(|_| size.is_multiple_of(80) && word(record.bytes, 2) == Some(24)).ok_or_else(bad)?;
        for entry in entries.as_chunks::<80>().0 {
            // The list may name a transaction that ended meanwhile, but its start must be in the backup.
            let begin = lsn(entry, 8).ok_or_else(bad)?;
            if begin < self.set.first_lsn || self.transactions.get(&entry[..6]).is_some_and(|active| active.begin != begin) {
                return Err(record.error("the checkpoint names a transaction that started before the log in the backup"));
            }
        }
        Ok(())
    }

    fn page_id(&self, record: Record<'_>) -> CasResult<PageId> {
        record.page().filter(|&(file, page)| self.set.files.iter().any(|f| {
            f.file_type == FILE_DATA && f.file_id == u32::from(file) && u64::from(page) < f.size_bytes / SQL_PAGE_SIZE as u64
        })).ok_or_else(|| record.page_error("address outside the data files of the backup"))
    }

    fn load(&mut self, id: PageId) -> CasResult<Option<Page>> {
        if let Some(page) = self.pages.get(id)? { return Ok(Some(page)); }
        let mut page = [0; SQL_PAGE_SIZE];
        if !(self.read_page)(id.0, id.1, &mut page)? { return Ok(None); }
        if page.iter().all(|&b| b == 0) { return Ok(None); }
        if page[0] != 1 || (word(&page, 36), dword(&page, 32)) != (Some(id.0), Some(id.1)) {
            return Err(invalid(format!("invalid header in page {}:{}", id.0, id.1)));
        }
        let flags = word(&page, 4).unwrap_or_default();
        if flags & PAGE_FLAG_CHECKSUM != 0 {
            if Some(compute_sql_page_checksum(&page)) != dword(&page, 60) {
                return Err(invalid(format!("page {}:{} failed its checksum", id.0, id.1)));
            }
        } else if flags & PAGE_FLAG_TORN_PAGE != 0 {
            let decoded = SqlPage::decode(&page)?;
            if decoded.verify_torn_page() != Some(true) {
                return Err(invalid(format!("page {}:{} failed its torn page check", id.0, id.1)));
            }
            page = decoded.raw;
            set_word(&mut page, 4, flags & !PAGE_FLAG_TORN_PAGE);
        }
        Ok(Some(page))
    }

    /// Journal entry: length (u16), offset of the previous entry of the transaction (u64), LSN, record.
    fn add_undo(&mut self, record: Record<'_>) -> CasResult<()> {
        let transaction = self.transactions.get_mut(&record.tx()).ok_or_else(|| record.error("missing transaction"))?;
        if self.journal.is_none() {
            self.journal = Some(self.backup.recovery_scratch()?);
        }
        let journal = &mut self.journal.as_mut().ok_or_else(|| record.error("missing undo file"))?.file;
        let mut entry = Vec::with_capacity(JOURNAL_HEADER + record.bytes.len());
        entry.extend((record.bytes.len() as u16).to_le_bytes());
        entry.extend(transaction.undo.map_or(u64::MAX, |(_, offset)| offset).to_le_bytes());
        entry.extend(record.lsn.0.to_le_bytes());
        entry.extend(record.lsn.1.to_le_bytes());
        entry.extend(record.lsn.2.to_le_bytes());
        entry.extend(record.bytes);
        journal.seek(SeekFrom::Start(self.journal_len))?;
        journal.write_all(&entry)?;
        transaction.undo = Some((record.lsn, self.journal_len));
        self.journal_len += entry.len() as u64;
        Ok(())
    }

    /// The record stored at `offset` and the entry before it in the same transaction.
    #[allow(clippy::type_complexity)]
    fn journal_entry(&mut self, offset: u64, record: Record<'_>) -> CasResult<(Vec<u8>, Option<(Lsn, u64)>)> {
        let bad = || record.error("invalid undo file");
        let journal = &mut self.journal.as_mut().ok_or_else(bad)?.file;
        let mut header = [0; JOURNAL_HEADER];
        journal.seek(SeekFrom::Start(offset))?;
        journal.read_exact(&mut header)?;
        let mut bytes = vec![0; usize::from(u16::from_le_bytes([header[0], header[1]]))];
        journal.read_exact(&mut bytes)?;
        let previous = u64::from_le_bytes(header[2..10].try_into().map_err(|_| bad())?);
        if previous == u64::MAX { return Ok((bytes, None)); }
        if previous >= offset { return Err(bad()); }
        journal.seek(SeekFrom::Start(previous))?;
        journal.read_exact(&mut header)?;
        Ok((bytes, Some((lsn(&header, 10).ok_or_else(bad)?, previous))))
    }

    /// Undoes the transactions still open at the end of the log, newest change first.
    fn undo(&mut self) -> CasResult<()> {
        let mut heads = BTreeMap::new();
        for tx in self.transactions.values() {
            if tx.prepared && tx.undo.is_some() {
                return Err(invalid(format!("the transaction started at LSN {} was prepared (LOP_PREP_XACT) but has no outcome", display_lsn(tx.begin))));
            }
            heads.extend(tx.undo);
        }
        while let Some((current, offset)) = heads.pop_last() {
            let position = Record { lsn: current, bytes: &[0; 24] };
            let (bytes, previous) = self.journal_entry(offset, position)?;
            self.undo_record(Record::new(current, &bytes)?)?;
            heads.extend(previous);
        }
        Ok(())
    }

    fn undo_record(&mut self, record: Record<'_>) -> CasResult<()> {
        let bad = || record.page_error("unsupported undo format, or the page does not match the image after the change");
        let mut id = self.page_id(record)?;
        let mut page = self.load(id)?.ok_or_else(|| record.page_error("the page to undo is missing"))?;
        if lsn(&page, 40).unwrap_or(ZERO_LSN) < record.lsn {
            return Err(record.page_error("the page is older than the change to undo"));
        }
        if self.is_nonclustered(record, &page)? { return Ok(()); }
        if !matches!(record.kind(), (0x02..=0x04 | 0x06 | 0x13, 2 | 0x13)) {
            unapply(record, &mut page, None).ok_or_else(bad)?;
            return self.pages.write(self.backup, id, page);
        }
        // A row of a clustered index is found by its key: it may have changed slot, and a page split
        // moves the upper rows to a new page on the right.
        let target = Target::of(record).ok_or_else(bad)?;
        for _ in 0..MAX_CHANGED_PAGES {
            if page[1] != 1 || page[3] != 0 || unit_of(&page) != record.unit() { break; }
            if let Some(slot) = target.find(&page, record) {
                unapply(record, &mut page, Some(slot)).ok_or_else(bad)?;
                return self.pages.write(self.backup, id, page);
            }
            let next = (word(&page, 20).unwrap_or_default(), dword(&page, 16).unwrap_or_default());
            if next == (0, 0) || next == id { break; }
            let Some(sibling) = self.load(next)? else { break };
            if (word(&sibling, 12), dword(&sibling, 8)) != (Some(id.0), Some(id.1)) { break; }
            (id, page) = (next, sibling);
        }
        Err(record.page_error("the row changed by the open transaction was not found for the undo"))
    }
}

/// `(m_objId, m_indexId)`: together they identify the allocation unit.
type Unit = (u32, u16);

fn unit_of(page: &Page) -> Unit {
    (dword(page, 24).unwrap_or_default(), word(page, 6).unwrap_or_default())
}

impl Record<'_> {
    fn unit(self) -> Unit {
        (dword(self.bytes, 32).unwrap_or_default(), word(self.bytes, 46).unwrap_or_default())
    }

    /// Bits of the differential map: page 6 of each GAM interval.
    fn is_differential_map(self) -> bool {
        let shape = match self.kind().0 {
            0x07 => word(self.bytes, 2) == Some(54) && self.bytes.len() == 56,
            _ => word(self.bytes, 2) == Some(62) && self.bytes.len() >= 64,
        };
        shape && dword(self.bytes, 24).is_some_and(|page| page % GAM_INTERVAL == 6)
    }

    /// Records without a page: locks, savepoints, counts and cache notices. The page records of the
    /// same transactions carry every change of a page, as `PagePrevLSN` proves for each one.
    fn changes_no_page(self) -> bool {
        let (length, size) = (word(self.bytes, 2), self.bytes.len());
        match self.kind() {
            // Extents a future differential backup has to copy.
            (0x07 | 0x11, 0x18) => self.is_differential_map(),
            (0x83, 0) => length == Some(64) && size >= 64,
            (0x84, 0) => length == Some(34) && size >= 40,
            // HOBT_DDL and HOBT_DELTA act on the metadata cache; COUNT_DELTA and the row changes of
            // the system tables carry what reaches the catalog.
            (0x89, 0) => length == Some(36) && size >= 36,
            (0x8c, 0) => length == Some(64) && size == 64,
            (0x8d, 0) => length == Some(24) && size >= 32,
            (0x8f, 0) => length == Some(30) && size >= 52,
            // Row versions of a split, kept in tempdb.
            (0x95, 0) => length == Some(48) && size == 48,
            (0xb0, 0) => length == Some(40) && size >= 40,
            (0xd3, 0) => length == Some(24) && size == 32,
            (0xdd, 0) => length == Some(26) && size >= 32,
            _ => false,
        }
    }

    fn has_page_header(self) -> bool {
        let (length, size) = (word(self.bytes, 2), self.bytes.len());
        match self.kind() {
            (0x01, 1..=6 | 0x0a | 0x1c) => length == Some(80) && size >= 84,
            (0x02, 1..=6) | (0x03, 1..=6 | 0x13) | (0x04, 1..=6 | 0x0b | 0x0d | 0x12 | 0x14) |
            (0x05, 1..=4 | 0x0b | 0x1c) | (0x06, 2) => length == Some(62) && size >= 68,
            (0x07, 8..=0x0b) => length == Some(54) && size >= 56,
            (0x0a, 0x0b) => length == Some(52) && size >= 52,
            (0x0b, 1..=4) => length == Some(60) && size >= 60,
            (0x0d, 2 | 3) => length == Some(62) && size == 64,
            (0x12, 2) => length == Some(208) && size == 208,
            (0x13, 2) => length == Some(96) && size == 96,
            (0x14, 2) => length == Some(52) && size >= 56,
            (0x16, 1..=4 | 0x1c) => length == Some(50) && size >= 56,
            _ => false,
        }
    }
}

fn set_word(page: &mut Page, at: usize, value: u16) {
    page[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn set_lsn(page: &mut Page, lsn: Lsn) {
    page[40..44].copy_from_slice(&lsn.0.to_le_bytes());
    page[44..48].copy_from_slice(&lsn.1.to_le_bytes());
    set_word(page, 48, lsn.2);
}

/// Variable parts of a row record: a count at 62, their lengths, then each one on a 4-byte boundary.
fn segments(bytes: &[u8]) -> Option<Vec<&[u8]>> {
    let count = usize::from(word(bytes, 62)?);
    let mut at = align4(64 + 2 * count);
    (0..count).map(|i| {
        let len = usize::from(word(bytes, 64 + 2 * i)?);
        let part = bytes.get(at..at + len)?;
        at += align4(len);
        Some(part)
    }).collect()
}

fn slot_at(slot: usize) -> Option<usize> {
    SQL_PAGE_SIZE.checked_sub((slot + 1) * 2).filter(|&at| at >= PAGE_HEADER)
}

fn slot_count(page: &Page) -> Option<usize> {
    word(page, 22).map(usize::from).filter(|&count| count <= (SQL_PAGE_SIZE - PAGE_HEADER) / 2)
}

/// Offset of the row in `slot`; 0 for the empty slot a heap keeps.
fn row_offset(page: &Page, slot: usize) -> Option<usize> {
    if slot >= slot_count(page)? { return None; }
    let at = usize::from(word(page, slot_at(slot)?)?);
    (at == 0 || (PAGE_HEADER..usize::from(word(page, 30)?)).contains(&at)).then_some(at)
}

fn row(page: &Page, slot: usize) -> Option<&[u8]> {
    let at = row_offset(page, slot).filter(|&at| at != 0)?;
    let rest = page.get(at..SQL_PAGE_SIZE - 2 * slot_count(page)?)?;
    let len = row_length(page, rest)?;
    if page[1] != 1 || len >= MIN_HEAP_ROW { return rest.get(..len); }
    // A heap pads a short row, so that a forwarding stub always fits in its place.
    let mut next = usize::from(word(page, 30)?);
    for i in 0..slot_count(page)? {
        next = Some(usize::from(word(page, slot_at(i)?)?)).filter(|&other| other > at).map_or(next, |other| next.min(other));
    }
    rest.get(..if next - at >= MIN_HEAP_ROW { MIN_HEAP_ROW } else { len })
}

/// Length of the row at the start of `bytes`, from its own structure.
fn row_length(page: &Page, bytes: &[u8]) -> Option<usize> {
    let end = match page[1] {
        3 | 4 => usize::from(word(bytes, 2)?),
        _ if bytes.first()? & 1 != 0 => compressed_row_length(bytes)?,
        2 => index_row_length(bytes, usize::from(word(page, 14)?))?,
        _ => data_row_length(bytes)?,
    };
    (end > 0 && end <= bytes.len()).then_some(end)
}

/// Null bitmap and variable columns, which follow the `fixed` bytes of a data or index row.
fn columns_end(bytes: &[u8], fixed: usize, flags: u8) -> Option<usize> {
    let mut end = fixed;
    if flags & 0x10 != 0 {
        end += 2 + usize::from(word(bytes, end)?).div_ceil(8);
    }
    if flags & 0x20 != 0 {
        let count = usize::from(word(bytes, end)?);
        let data = end + 2 + count * 2;
        end = if count == 0 { data } else { usize::from(word(bytes, data - 2)? & 0x7fff) };
        if end < data { return None; }
    }
    Some(end)
}

fn data_row_length(bytes: &[u8]) -> Option<usize> {
    let flags = *bytes.first()?;
    if flags & 0x0e == 4 { return Some(9); } // Forwarding stub: status and the address of the row.
    if flags & 0x0e == 0x0e { return Some(1 + if flags & 0x40 != 0 { VERSION_TAG } else { 0 }); } // Deleted, only its version left.
    let fixed = usize::from(word(bytes, 2)?);
    if fixed < 4 || !matches!(flags & 0x0e, 0 | 2 | 0x0c) { return None; }
    Some(columns_end(bytes, fixed, flags)? + if flags & 0x40 != 0 { VERSION_TAG } else { 0 })
}

fn index_row_length(bytes: &[u8], fixed: usize) -> Option<usize> {
    let flags = *bytes.first()?;
    if fixed == 0 || !matches!(flags & 0x0e, 6 | 0x0a) { return None; }
    Some(columns_end(bytes, fixed, flags)? + if flags & 0x40 != 0 { VERSION_TAG } else { 0 })
}

/// Row of a table with ROW or PAGE compression: column count, 4-bit descriptors, short values in groups
/// of 30 columns, then the long values with their end offsets.
fn compressed_row_length(bytes: &[u8]) -> Option<usize> {
    let flags = *bytes.first()?;
    if flags & 0x1c == 8 { return Some(9); }
    let first = usize::from(*bytes.get(1)?);
    let (columns, mut at) = if first & 0x80 != 0 { ((first & 0x7f) << 8 | usize::from(*bytes.get(2)?), 3) } else { (first, 2) };
    let descriptors = bytes.get(at..at + columns.div_ceil(2))?;
    let groups = columns.saturating_sub(1) / 30;
    at += descriptors.len() + groups;
    for i in 0..columns {
        at += match descriptors[i / 2] >> (4 * (i % 2)) & 15 {
            0 | 1 | 10 | 11 => 0,
            n @ 2..=9 => usize::from(n) - 1,
            12 => 1,
            _ => return None,
        };
    }
    if flags & 0x20 != 0 {
        let count = usize::from(word(bytes, at + 1)?);
        let data = at + 3 + count * 2;
        if count == 0 || bytes.get(at) != Some(&1) { return None; }
        at = data + groups + usize::from(word(bytes, data - 2)? & 0x3fff);
    }
    if flags & 0x1c == 0x10 { at += 8; }
    if flags & 2 != 0 { at += VERSION_TAG; }
    Some(at)
}

// ponytail: ms_rowcomp (tables with ROW and PAGE compression) parses the same records to get values;
// join the two when both are in the same branch.
/// Column of a row in the compressed format.
#[derive(Clone, PartialEq)]
enum Cell {
    Null,
    True,
    Symbol(u8),
    Value(Vec<u8>),
    /// Pointer to a value stored out of the row.
    OffRow(Vec<u8>),
}

struct CompressedRow {
    status: u8,
    cells: Vec<Cell>,
    /// Unused half of the last descriptor byte.
    pad: u8,
    /// Address of a forwarded row and version tag.
    tail: Vec<u8>,
}

impl CompressedRow {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let len = compressed_row_length(bytes)?;
        let (status, first) = (bytes[0], usize::from(*bytes.get(1)?));
        let (columns, mut at) = if first & 0x80 != 0 { ((first & 0x7f) << 8 | usize::from(*bytes.get(2)?), 3) } else { (first, 2) };
        let kinds = bytes.get(at..at + columns.div_ceil(2))?;
        let kind = |i: usize| kinds[i / 2] >> (4 * (i % 2)) & 15;
        let groups = columns.saturating_sub(1) / 30;
        at += kinds.len() + groups;
        let mut cells = Vec::with_capacity(columns);
        for i in 0..columns {
            let size = match kind(i) { n @ 2..=9 => usize::from(n) - 1, 12 => 1, _ => 0 };
            let value = bytes.get(at..at + size)?;
            at += size;
            cells.push(match kind(i) {
                0 => Cell::Null,
                11 => Cell::True,
                12 => Cell::Symbol(value[0]),
                _ => Cell::Value(value.to_vec()),
            });
        }
        if status & 0x20 != 0 {
            let count = usize::from(word(bytes, at + 1)?);
            let (ends, data) = (at + 3, at + 3 + count * 2 + groups);
            let (mut n, mut start) = (0, 0);
            for i in (0..columns).filter(|&i| kind(i) == 10) {
                let end = word(bytes, ends + 2 * n)?;
                let value = bytes.get(data + start..data + usize::from(end & 0x3fff))?.to_vec();
                cells[i] = match end & 0xc000 { 0 => Cell::Value(value), 0x8000 => Cell::OffRow(value), _ => return None };
                (n, start) = (n + 1, usize::from(end & 0x3fff));
            }
            if n != count { return None; }
            at = data + start;
        }
        let pad = if !columns.is_multiple_of(2) { kinds[columns / 2] >> 4 } else { 0 };
        Some(Self { status, cells, pad, tail: bytes.get(at..len)?.to_vec() })
    }

    fn encode(&self) -> Option<Vec<u8>> {
        let columns = self.cells.len();
        let (mut kinds, mut short, mut ends, mut long) = (vec![0u8; columns.div_ceil(2)], Vec::new(), Vec::new(), Vec::new());
        let (mut short_groups, mut long_groups, mut group) = (Vec::new(), Vec::new(), (0, 0));
        for (i, cell) in self.cells.iter().enumerate() {
            if i > 0 && i % 30 == 0 {
                short_groups.push(u8::try_from(short.len() - group.0).ok()?);
                long_groups.push((ends.len() - group.1) as u8);
                group = (short.len(), ends.len());
            }
            let kind = match cell {
                Cell::Null => 0,
                Cell::True => 11,
                Cell::Symbol(symbol) => { short.push(*symbol); 12 }
                Cell::Value(value) if value.len() <= 8 => { short.extend_from_slice(value); value.len() as u8 + 1 }
                Cell::Value(value) => { long.extend_from_slice(value); ends.push(long.len() as u16); 10 }
                Cell::OffRow(value) => { long.extend_from_slice(value); ends.push(long.len() as u16 | 0x8000); 10 }
            };
            kinds[i / 2] |= kind << (4 * (i % 2));
        }
        if !columns.is_multiple_of(2) { kinds[columns / 2] |= self.pad << 4; }
        if long.len() > 0x3fff { return None; }
        let mut out = vec![self.status & !0x20 | if ends.is_empty() { 0 } else { 0x20 }];
        if columns > 127 { out.push((columns >> 8) as u8 | 0x80); }
        out.push(columns as u8);
        out.extend(kinds);
        out.extend(short_groups);
        out.extend(short);
        if !ends.is_empty() {
            out.push(1);
            out.extend((ends.len() as u16).to_le_bytes());
            out.extend(ends.iter().flat_map(|end| end.to_le_bytes()));
            out.extend(long_groups);
            out.extend(long);
        }
        out.extend_from_slice(&self.tail);
        Some(out)
    }
}

/// Compression information of a page: one anchor value per column, whose prefix the rows reuse, and the
/// values that repeat in the page.
struct Dictionary {
    anchors: Vec<Cell>,
    values: Vec<Vec<u8>>,
}

impl Dictionary {
    fn parse(info: &[u8]) -> Option<Self> {
        let flags = *info.first()?;
        if flags & !7 != 0 || flags & 6 == 0 { return None; }
        let (split, start) = if flags & 6 == 6 { (usize::from(word(info, 3)?), 7) } else { (if flags & 2 != 0 { info.len() } else { 5 }, 5) };
        let anchors = if flags & 2 != 0 { CompressedRow::parse(info.get(start..split)?)?.cells } else { Vec::new() };
        let mut values = Vec::new();
        if flags & 4 != 0 {
            let entries = info.get(split..)?;
            let count = usize::from(word(entries, 0)?);
            let mut from = 2 + 2 * count;
            for i in 0..count {
                let to = usize::from(word(entries, 2 + 2 * i)?);
                values.push(entries.get(from..to)?.to_vec());
                from = to;
            }
        }
        Some(Self { anchors, values })
    }

    fn anchor(&self, column: usize) -> Option<&[u8]> {
        match self.anchors.get(column) { Some(Cell::Value(value)) => Some(value), _ => None }
    }

    fn expand(&self, column: usize, cell: &Cell) -> Option<Cell> {
        let value = match cell {
            Cell::Symbol(symbol) => self.values.get(usize::from(*symbol))?,
            Cell::Value(value) => value,
            other => return Some(other.clone()),
        };
        let Some(anchor) = self.anchor(column) else { return Some(Cell::Value(value.clone())) };
        let (prefix, rest) = match value.as_slice() {
            [] => (anchor.len(), &[][..]),
            [n, rest @ ..] if n & 0x80 == 0 => (usize::from(*n), rest),
            [n, low, rest @ ..] => (usize::from(n & 0x7f) << 8 | usize::from(*low), rest),
            _ => return None,
        };
        Some(Cell::Value([anchor.get(..prefix)?, rest].concat()))
    }

    fn reduce(&self, column: usize, cell: &Cell) -> Cell {
        let Cell::Value(value) = cell else { return cell.clone() };
        let mut out = value.clone();
        if let Some(anchor) = self.anchor(column) {
            let prefix = value.iter().zip(anchor).take_while(|(a, b)| a == b).count();
            out.clear();
            if value != anchor {
                if prefix > 127 { out.push((prefix >> 8) as u8 | 0x80); }
                out.push(prefix as u8);
                out.extend_from_slice(&value[prefix..]);
            }
        }
        let symbol = self.values.iter().take(256).position(|entry| *entry == out).filter(|_| out.len() > 1);
        symbol.map_or(Cell::Value(out), |symbol| Cell::Symbol(symbol as u8))
    }
}

/// The row as the log describes it: with ROW compression only, whatever the compression of the page.
fn logical(page: &Page, slot: usize) -> Option<Vec<u8>> {
    let bytes = row(page, slot)?;
    let info = compression_info(page)?;
    if info.is_empty() || bytes[0] & 0x1c == 8 { return Some(bytes.to_vec()); }
    recode(&Dictionary::parse(info)?, bytes, Dictionary::expand)
}

fn recode(dictionary: &Dictionary, bytes: &[u8], cell: impl Fn(&Dictionary, usize, &Cell) -> Option<Cell>) -> Option<Vec<u8>> {
    let mut row = CompressedRow::parse(bytes)?;
    for (column, value) in row.cells.iter_mut().enumerate() { *value = cell(dictionary, column, value)?; }
    row.encode()
}

/// The row as this page stores it.
fn stored(page: &Page, bytes: &[u8]) -> Option<Vec<u8>> {
    reduced(compression_info(page)?, bytes)
}

fn reduced(info: &[u8], bytes: &[u8]) -> Option<Vec<u8>> {
    if info.is_empty() || bytes.first()? & 0x1c == 8 { return Some(bytes.to_vec()); }
    recode(&Dictionary::parse(info)?, bytes, |dictionary, column, cell| Some(dictionary.reduce(column, cell)))
}

/// PAGE compression of a page that got full: the record carries the new compression information, and
/// the server encodes the rows again. Without it, the attempt did not pay off.
fn compress_page(bytes: &[u8], page: &mut Page) -> Option<()> {
    if page[1] != 1 { return None; }
    if word(bytes, 48)? == 0 {
        if page[2] & 0x80 != 0 { set_word(page, PAGE_HEADER + 1, 0); }
        return Some(());
    }
    let info = bytes.get(56..56 + usize::from(word(bytes, 54)?))?;
    let count = slot_count(page)?;
    let mut rows = Vec::with_capacity(count);
    for slot in 0..count {
        rows.push(if row_offset(page, slot)? == 0 { None } else { Some(reduced(info, &logical(page, slot)?)?) });
    }
    page[2] |= 0x80;
    page.get_mut(PAGE_HEADER..PAGE_HEADER + info.len())?.copy_from_slice(info);
    if compression_info(page)? != info { return None; }
    let mut at = PAGE_HEADER + info.len();
    for (slot, row) in rows.iter().enumerate() {
        let Some(row) = row else { continue };
        if at + row.len() > SQL_PAGE_SIZE - 2 * count { return None; }
        page[at..at + row.len()].copy_from_slice(row);
        set_word(page, slot_at(slot)?, at as u16);
        at += row.len();
    }
    set_word(page, 28, (SQL_PAGE_SIZE - 2 * count).checked_sub(at)? as u16);
    set_word(page, 30, at as u16);
    Some(())
}

/// Moves every row to the start of the page, except the one in `replaced`, which is about to be rewritten.
fn compact(page: &mut Page, replaced: usize) -> Option<()> {
    let old = *page;
    let mut at = PAGE_HEADER + compression_info(&old)?.len();
    for slot in 0..slot_count(&old)? {
        if slot == replaced || row_offset(&old, slot)? == 0 { continue; }
        let row = row(&old, slot)?;
        page.get_mut(at..at + row.len())?.copy_from_slice(row);
        set_word(page, slot_at(slot)?, at as u16);
        at += row.len();
    }
    set_word(page, 30, at as u16);
    Some(())
}

/// Compression information of a page compressed with PAGE: it sits before the rows.
fn compression_info(page: &Page) -> Option<&[u8]> {
    if page[1] != 1 || page[2] & 0x80 == 0 { return Some(&[]); }
    let size_at = PAGE_HEADER + if page[PAGE_HEADER] & 6 == 6 { 5 } else { 3 };
    page.get(PAGE_HEADER..PAGE_HEADER + usize::from(word(page, size_at)?))
}

/// Writes the content of an existing slot, moving the row when it no longer fits where it was.
fn put_row(page: &mut Page, slot: usize, new: &[u8]) -> Option<()> {
    let old = row_offset(page, slot)?;
    let old_len = if old == 0 { 0 } else { row(page, slot)?.len() };
    let limit = SQL_PAGE_SIZE - 2 * slot_count(page)?;
    let at = if new.len() <= old_len { old } else {
        // A slot at or past `m_freeData` would come back to life under the new row.
        for i in 0..slot_count(page)? { row_offset(page, i)?; }
        if usize::from(word(page, 30)?) + new.len() > limit { compact(page, slot)?; }
        let at = usize::from(word(page, 30)?);
        if at < PAGE_HEADER || at + new.len() > limit { return None; }
        set_word(page, 30, (at + new.len()) as u16);
        set_word(page, slot_at(slot)?, at as u16);
        at
    };
    page.get_mut(at..at + new.len())?.copy_from_slice(new);
    let free = (usize::from(word(page, 28)?) + old_len).checked_sub(new.len())?;
    set_word(page, 28, free as u16);
    let len = row_length(page, new)?;
    (len == new.len() || len < new.len() && new.len() == MIN_HEAP_ROW).then_some(())
}

/// Opens `slot` and writes `new` there. A heap or text page reuses an empty slot and never moves the
/// others; an index keeps its slots in key order.
fn insert_row(page: &mut Page, slot: usize, new: &[u8], ordered: bool) -> Option<()> {
    let count = slot_count(page)?;
    if ordered || slot >= count {
        if ordered && slot > count { return None; }
        let added = if ordered { 1 } else { slot + 1 - count };
        let bottom = slot_at(count + added - 1)?;
        if usize::from(word(page, 30)?) > bottom { compact(page, usize::MAX)?; }
        if usize::from(word(page, 30)?) > bottom { return None; }
        let low = SQL_PAGE_SIZE - 2 * count;
        page.copy_within(low..SQL_PAGE_SIZE - 2 * slot.min(count), bottom);
        set_word(page, 22, (count + added) as u16);
        set_word(page, 28, word(page, 28)?.checked_sub(2 * added as u16)?);
        for i in if ordered { slot..slot + 1 } else { count..count + added } {
            set_word(page, slot_at(i)?, 0);
        }
    } else if row_offset(page, slot)? != 0 {
        return None;
    }
    put_row(page, slot, new)
}

/// Removes the rows of `slots`: an index closes the gap, a heap keeps the slots empty.
fn remove_rows(page: &mut Page, slots: std::ops::Range<usize>, ordered: bool) -> Option<()> {
    let count = slot_count(page)?;
    if slots.end > count || slots.is_empty() { return None; }
    let mut free = usize::from(word(page, 28)?);
    for slot in slots.clone() { free += row(page, slot)?.len(); }
    if ordered {
        let bottom = SQL_PAGE_SIZE - 2 * count;
        page.copy_within(bottom..SQL_PAGE_SIZE - 2 * slots.end, bottom + 2 * slots.len());
        set_word(page, 22, (count - slots.len()) as u16);
        free += 2 * slots.len();
    } else {
        for slot in slots { set_word(page, slot_at(slot)?, 0); }
    }
    set_word(page, 28, free as u16);
    Some(())
}

fn is_ghost(page: &Page, row: &[u8]) -> bool {
    match (page[1], row[0] & 1) {
        (2, _) => row[0] & 0x0e == 0x0a,
        (_, 1) => matches!(row[0] & 0x1c, 4 | 0x0c),
        _ => matches!(row[0] & 0x0e, 0x0c | 0x0e),
    }
}

fn set_ghost(page: &mut Page, slot: usize, ghost: bool) -> Option<()> {
    let old = row(page, slot)?;
    if is_ghost(page, old) == ghost { return None; }
    let status = match (page[1], old[0] & 1, ghost) {
        (1, 0, true) if old[0] & 0x0e == 0 => old[0] | 0x0c,
        (1, 1, true) if old[0] & 0x1c == 0 => old[0] | 0x0c,
        (1, 0, false) => old[0] & !0x0e,
        (1, 1, false) => old[0] & !0x1c,
        _ => return None,
    };
    let at = row_offset(page, slot)?;
    page[at] = status;
    let ghosts = word(page, 58)?;
    set_word(page, 58, if ghost { ghosts.saturating_add(1) } else { ghosts.saturating_sub(1) });
    Some(())
}

/// Status byte without the ghost and versioning bits, and the length without the version tag: the log
/// carries the row as it was before them.
fn body(row: &[u8]) -> (u8, &[u8]) {
    let (kind, tag) = match row.first() {
        None => return (0, row),
        Some(status) if status & 1 != 0 => (status & !0x1e, status & 2 != 0),
        Some(status) if status & 0x0e == 6 || status & 0x0e == 0x0a => (status & 0xb0 | 6, status & 0x40 != 0),
        Some(status) => (status & 0xb0, status & 0x40 != 0),
    };
    (kind, &row[1..row.len() - if tag { VERSION_TAG.min(row.len() - 1) } else { 0 }])
}

fn same_row(stored: &[u8], logged: &[u8]) -> bool {
    !stored.is_empty() && !logged.is_empty() && body(stored) == body(logged)
}

fn fingerprint(row: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    body(row).hash(&mut hasher);
    hasher.finish()
}

/// Lock resource of a row in a record: `01 01 00 0c`, unit, ..., and the hash of the key in the last 6 bytes.
fn key_hash(lock: &[u8]) -> Option<[u8; 6]> {
    if !lock.starts_with(&[1, 1, 0, 0x0c]) || !matches!(lock.len(), 22 | 26) { return None; }
    lock[lock.len() - 6..].try_into().ok()
}

/// Whether the slot of a compensation holds the row that the undone record inserted.
fn same_inserted_row(record: Record<'_>, page: &Page, undone: &[u8]) -> Option<bool> {
    let slot = usize::from(word(record.bytes, 30)?);
    let inserted = *segments(undone)?.first()?;
    Some(undone[22] == 2 && undone.get(24..36)? == record.bytes.get(24..36)? && same_row(&logical(page, slot)?, inserted))
}

/// What a delete with row versions (flag 0x400) leaves in the place of a forwarded row of a heap: a row
/// without columns, with the address of the forwarding stub and the version tag. The next delete of the
/// transaction removes it.
fn version_stub(record: &[u8], deleted: &[u8]) -> Option<Vec<u8>> {
    let status = *deleted.first()?;
    if record[23] != 1 || word(record, 58)? & 0x400 == 0 || status & 0x4f != 0x42 { return None; }
    let address_and_tag = deleted.get(deleted.len().checked_sub(10 + VERSION_TAG)?..)?;
    Some([&[0x62, 1, 4, 0, 1, 0, 0x12, 0x80], address_and_tag].concat())
}

/// Replaces `span` bytes at `offset` of a row. `before` is checked when the record carries it.
fn splice(page: &mut Page, slot: usize, offset: usize, span: usize, before: Option<&[u8]>, after: &[u8]) -> Option<()> {
    let old = logical(page, slot)?;
    let end = offset.checked_add(span)?;
    if before.is_some_and(|before| old.get(offset..end) != Some(before)) { return None; }
    let mut new = Vec::with_capacity(old.len() + after.len());
    new.extend_from_slice(old.get(..offset)?);
    new.extend_from_slice(after);
    new.extend_from_slice(old.get(end..)?);
    if matches!(page[1], 3 | 4) && span != after.len() {
        let size = u16::try_from(new.len()).ok()?;
        new.get_mut(2..4)?.copy_from_slice(&size.to_le_bytes());
    }
    put_row(page, slot, &stored(page, &new)?)
}

fn exchange(page: &mut Page, at: usize, before: &[u8], after: &[u8]) -> Option<()> {
    let target = page.get_mut(at..at + before.len())?;
    if before.len() != after.len() || target != before { return None; }
    target.copy_from_slice(after);
    Some(())
}

/// PFS bytes, one per page. The low 4 bits (free space and ghost notice) are hints that also change
/// without a record of the same transaction.
fn exchange_pfs(page: &mut Page, at: usize, before: &[u8], after: &[u8]) -> Option<()> {
    let target = page.get_mut(at..at + before.len()).filter(|_| at + before.len() <= 8188)?;
    if before.len() != after.len() || target.iter().zip(before).any(|(a, b)| a & 0xf0 != b & 0xf0) { return None; }
    target.copy_from_slice(after);
    Some(())
}

/// Applies a record to the page it names.
fn apply(record: Record<'_>, page: &mut Page, compensation: bool) -> Option<()> {
    let (bytes, kind) = (record.bytes, record.kind());
    let slot = usize::from(word(bytes, 30)?);
    let ordered = matches!((page[1], kind.1), (2, _) | (1, 2 | 0x13));
    match kind.0 {
        0x01 => format_page(record, page),
        0x02 => {
            let parts = segments(bytes)?;
            let rows = parts.get(..parts.len().checked_sub(2)?).filter(|rows| !rows.is_empty())?;
            // Undo of a delete whose ghost is still in the page.
            if compensation && rows.len() == 1 && word(bytes, 58)? & 2 != 0 {
                let old = logical(page, slot)?;
                if !is_ghost(page, &old) || !same_row(&old, rows[0]) { return None; }
                return set_ghost(page, slot, false);
            }
            // The rows moved by a page split come as they are stored.
            for (i, row) in rows.iter().enumerate() {
                if rows.len() > 1 { insert_row(page, slot + i, row, ordered)?; } else { insert_row(page, slot, &stored(page, row)?, ordered)?; }
            }
            Some(())
        }
        0x03 => {
            let logged = *segments(bytes)?.first()?;
            let old = logical(page, slot)?;
            // A compensation removes what the transaction inserted and carries no image.
            if !(compensation && logged.is_empty() || same_row(&old, logged)) { return None; }
            if kind.1 == 0x13 { return set_ghost(page, slot, true); }
            if let Some(stub) = version_stub(bytes, logged) { return put_row(page, slot, &stub); }
            remove_rows(page, slot..slot + 1, ordered)
        }
        0x04 | 0x05 => {
            let parts = segments(bytes)?;
            let (before, after) = (*parts.first()?, *parts.get(1)?);
            let (offset, span) = (usize::from(word(bytes, 56)?), usize::from(word(bytes, 58)?));
            match (kind.0, page[1]) {
                // Header fields: page type, type flags, previous and next page.
                (5, _) if matches!((offset, before.len()), (1 | 2, 1) | (8 | 16, 6)) => exchange(page, offset, before, after),
                (4, 11) if slot == 0 && offset >= 4 => exchange_pfs(page, PAGE_HEADER + offset, before, after),
                (4, 13) if slot == 0 && offset >= 4 => exchange(page, PAGE_HEADER + offset, before, after),
                (4, 1..=4) if compensation => splice(page, slot, offset, span, None, after),
                (4, 1..=4) if span == before.len() => splice(page, slot, offset, span, Some(before), after),
                _ => None,
            }
        }
        0x06 => modify_columns(bytes, page, slot, false),
        0x07 if kind.1 == 0x0b => ghost_notice(bytes, page),
        0x07 => change_extent(record, page, false),
        0x0a => {
            // PFS byte of a page: only the free space (low 3 bits) may change here.
            let (at, after, before) = (PAGE_HEADER + usize::from(word(bytes, 48)?), *bytes.get(50)?, *bytes.get(51)?);
            if page[1] != 11 || !(PAGE_HEADER + 4..8188).contains(&at) || after & !7 != before & !7 { return None; }
            exchange(page, at, &[before], &[after])
        }
        0x0b => {
            let slots = slot..slot + usize::from(word(bytes, 54)?);
            if slots.end != slot_count(page)? { return None; }
            let removed: Option<usize> = slots.clone().map(|slot| Some(row(page, slot)?.len() + 2)).sum();
            // With PAGE compression the rows encoded here may differ in size from those of the server.
            if page[2] & 0x80 == 0 && removed? != usize::from(word(bytes, 56)?) { return None; }
            remove_rows(page, slots, true)
        }
        0x0d => {
            if !is_ghost(page, row(page, slot)?) { return None; }
            remove_rows(page, slot..slot + 1, true)?;
            set_word(page, 58, word(page, 58)?.saturating_sub(1));
            Some(())
        }
        0x12 => count_delta(record, page, slot),
        0x13 => root_change(bytes, page, slot, false),
        0x14 => compress_page(bytes, page),
        // Start and end marks of a system transaction: they only advance the LSN of the page.
        0x16 => (word(bytes, 30) == Some(u16::MAX) && *bytes.get(48)? <= 1).then_some(()),
        _ => None,
    }
}

/// Reverts a record of a transaction that never committed. `found` is where the row is now.
fn unapply(record: Record<'_>, page: &mut Page, found: Option<usize>) -> Option<()> {
    let (bytes, kind) = (record.bytes, record.kind());
    let slot = found.unwrap_or(usize::from(word(bytes, 30)?));
    let ordered = page[1] == 2;
    match kind.0 {
        // The rows inserted later are undone by their own records; an image brings its rows along.
        0x01 => {
            if page[1] == 1 && bytes.len() > 100 { set_word(page, 22, 0); }
            Some(())
        }
        0x02 => {
            let parts = segments(bytes)?;
            if parts.len() != 3 || !same_row(&logical(page, slot)?, parts[0]) { return None; }
            if kind.1 == 2 { set_ghost(page, slot, true) } else { remove_rows(page, slot..slot + 1, ordered) }
        }
        0x03 if kind.1 == 0x13 => set_ghost(page, slot, false),
        0x03 => {
            let logged = *segments(bytes)?.first()?;
            let image = stored(page, logged)?;
            match version_stub(bytes, logged) {
                Some(stub) => (row(page, slot)? == stub).then(|| put_row(page, slot, &image))?,
                None => insert_row(page, slot, &image, ordered),
            }
        }
        0x04 | 0x05 => {
            let parts = segments(bytes)?;
            let (before, after) = (*parts.first()?, *parts.get(1)?);
            let offset = usize::from(word(bytes, 56)?);
            match (kind.0, page[1]) {
                (5, _) => exchange(page, offset, after, before),
                (4, 11) => exchange_pfs(page, PAGE_HEADER + offset, after, before),
                (4, 13) => exchange(page, PAGE_HEADER + offset, after, before),
                (4, 1..=4) => splice(page, slot, offset, after.len(), Some(after), before),
                _ => None,
            }
        }
        0x06 => modify_columns(bytes, page, slot, true),
        0x07 if kind.1 != 0x0b => change_extent(record, page, true),
        0x13 => root_change(bytes, page, slot, true),
        _ => None,
    }
}

/// How to recognise the row that a record of a clustered index changed.
enum Target<'a> {
    Image(&'a [u8]),
    Key(&'a [u8]),
    /// Row of `sysallocunits`: owner and unit.
    Unit(&'a [u8]),
}

impl<'a> Target<'a> {
    fn of(record: Record<'a>) -> Option<Self> {
        if record.kind().0 == 0x13 { return record.bytes.get(56..70).map(Self::Unit); }
        let parts = segments(record.bytes)?;
        match record.kind().0 {
            2 | 3 => parts.first().map(|row| Self::Image(row)),
            _ => parts.get(2).map(|key| Self::Key(key)),
        }
    }

    fn find(&self, page: &Page, record: Record<'_>) -> Option<usize> {
        // Only the row deleted by the transaction can be a ghost, and only an undone delete looks for it.
        let ghost = record.kind().0 == 3;
        let matches = |slot: usize| logical(page, slot).is_some_and(|row| is_ghost(page, &row) == ghost && match self {
            Self::Image(logged) => same_row(&row, logged),
            Self::Key(key) => has_key(&row, key),
            Self::Unit(unit) => row.get(13..21) == unit.get(..8) && row.get(6..12) == unit.get(8..),
        });
        // Equal images are interchangeable; equal keys (an index that is not unique) are not.
        let mut found = (0..slot_count(page)?).filter(|&slot| matches(slot));
        let first = found.next()?;
        (matches!(self, Self::Image(_)) || found.next().is_none()).then_some(first)
    }
}

/// Whether a data row has the key logged as an index row. In a clustered index the key columns come
/// first, both among the fixed-length columns and among the variable-length ones.
fn has_key(row: &[u8], key: &[u8]) -> bool {
    let (Some(&flags), Some(&status)) = (key.first(), row.first()) else { return false };
    if flags & 1 != 0 {
        // Compressed rows: the key is the row cut after the key columns.
        return CompressedRow::parse(row).zip(CompressedRow::parse(key)).is_some_and(|(row, key)| !key.cells.is_empty() && row.cells.starts_with(&key.cells));
    }
    if status & 1 != 0 { return false; }
    let variable = |bytes: &[u8], fixed: usize, flags: u8| -> Option<Vec<Vec<u8>>> {
        if flags & 0x20 == 0 { return Some(Vec::new()); }
        let at = columns_end(bytes, fixed, flags & 0x10)?;
        let count = usize::from(word(bytes, at)?);
        let mut start = at + 2 + count * 2;
        (0..count).map(|i| {
            let end = usize::from(word(bytes, at + 2 + i * 2)? & 0x7fff);
            let value = bytes.get(start..end)?.to_vec();
            start = end;
            Some(value)
        }).collect()
    };
    let Some(values) = word(row, 2).and_then(|fixed| variable(row, usize::from(fixed), status)) else { return false };
    // The key does not say how many of its bytes are fixed. The real length is one of those that fit its
    // structure, so a row that matches under all of them has this key.
    let mut lengths = (1..key.len()).filter(|&fixed| columns_end(key, fixed, flags) == Some(key.len()) && word(key, fixed) != Some(0)).peekable();
    lengths.peek().is_some() && lengths.all(|fixed| {
        row.get(4..3 + fixed) == key.get(1..fixed) &&
            variable(key, fixed, flags).is_some_and(|keys| values.len() >= keys.len() && values[..keys.len()] == keys[..])
    })
}

/// PFS bit that tells the cleanup task that a page has ghost rows; three bits after the page index.
fn ghost_notice(bytes: &[u8], page: &mut Page) -> Option<()> {
    let bit = usize::from(word(bytes, 48)?);
    if page[1] != 11 || word(bytes, 50) != Some(1) || bit % 8 != 3 || !(32..8092 * 8).contains(&bit) { return None; }
    let byte = &mut page[PAGE_HEADER + bit / 8];
    *byte = *byte & !8 | if word(bytes, 52)? != 0 { 8 } else { 0 };
    Some(())
}

/// Extent bit of a GAM, SGAM or IAM page.
fn change_extent(record: Record<'_>, page: &mut Page, undo: bool) -> Option<()> {
    let bytes = record.bytes;
    if page[1] != record.kind().1 || word(bytes, 30) != Some(1) || word(bytes, 50) != Some(1) { return None; }
    let (bit, set) = (usize::from(word(bytes, 48)?), (word(bytes, 52)? != 0) ^ undo);
    let start = usize::from(word(page, slot_at(1)?)?);
    // The bitmap is a record of 7992 bytes: a header of 4, counted by the logged offset, and the bits.
    if start != 190 || word(page, start + 2) != Some(7992) || !(32..7992 * 8).contains(&bit) { return None; }
    let (byte, mask) = (&mut page[start + bit / 8], 1 << (bit % 8));
    if (*byte & mask != 0) == set { return None; }
    *byte ^= mask;
    Some(())
}

/// First page, root page or first IAM page of an allocation unit, in its row of `sysallocunits`.
fn root_change(bytes: &[u8], page: &mut Page, slot: usize, undo: bool) -> Option<()> {
    let row = row(page, slot)?;
    let offset = dword(bytes, 88)? as usize;
    if dword(page, 24) != Some(7) || row.get(13..21)? != bytes.get(56..64)? || row.get(6..12)? != bytes.get(64..70)? || !matches!(offset, 27 | 33 | 39) { return None; }
    let (new, old) = (bytes.get(72..78)?, bytes.get(80..86)?);
    let at = row_offset(page, slot)? + offset;
    page.get_mut(at..at + 6)?.copy_from_slice(if undo { old } else { new });
    Some(())
}

fn count_delta(record: Record<'_>, page: &mut Page, slot: usize) -> Option<()> {
    let bytes = record.bytes;
    let owner = dword(bytes, 32)?;
    let stored = row(page, slot)?;
    let (identity, size) = (if owner == 7 { 15 } else { 6 }, word(stored, 2)?);
    if page[1] != 1 || stored[0] != 0x10 || stored.get(identity..identity + 6)? != bytes.get(58..64)? { return None; }
    // Each value of 8 bytes is followed by its offset in the row; offset 0 = not used.
    let (first, offsets): (usize, &[usize]) = match (owner, word(bytes, 48)?) {
        (7, 0 | 3 | 4) if size == 69 => (80, &[45, 53, 61]),
        (5, 1) if size == 57 => (80, &[31]),
        (3, 2) if matches!(size, 54 | 58) && stored.get(16..20)? == bytes.get(80..84)? => (88, &[20]),
        _ => return None,
    };
    let start = row_offset(page, slot)?;
    for i in 0..offsets.len() {
        let at = first + 16 * i;
        let offset = word(bytes, at + 8)?.into();
        if offset == 0 { continue; }
        if !offsets.contains(&offset) { return None; }
        page.get_mut(start + offset..start + offset + 8)?.copy_from_slice(bytes.get(at..at + 8)?);
    }
    Some(())
}

/// New page. The log carries the header fields of an empty page, or the image of a full one: the whole
/// page, or its start and its slot array.
fn format_page(record: Record<'_>, page: &mut Page) -> Option<()> {
    let bytes = record.bytes;
    let (id, unit) = (record.page()?, record.unit());
    let (page_type, level) = (bytes[48], bytes[50]);
    if !matches!((record.kind().1, page_type, level), (1 | 2, 1, 0) | (3, 2, 0) | (4, 2, 1..) | (5, 3, 0) | (6, 4, 0) | (0x0a, 10, 0) | (0x1c, 1 | 19, 0)) ||
        word(bytes, 30) != Some(u16::MAX) || unit.0 == 0
    {
        return None;
    }
    *page = [0; SQL_PAGE_SIZE];
    let parts = usize::from(word(bytes, 80)?);
    if bytes.len() > 100 {
        let mut at = align4(82 + 2 * parts);
        for i in 0..parts {
            let len = usize::from(word(bytes, 82 + 2 * i)?);
            let image = bytes.get(at..at + len)?;
            let start = if i == 0 { 0 } else { SQL_PAGE_SIZE.checked_sub(len)? };
            page.get_mut(start..start + len)?.copy_from_slice(image);
            at += align4(len);
        }
        let valid = matches!(parts, 1 | 2) && page[..2] == [1, page_type] && page[3] == level && unit_of(page) == unit &&
            (word(page, 36), dword(page, 32)) == (Some(id.0), Some(id.1));
        return valid.then_some(());
    }
    (page[0], page[1], page[3]) = (1, page_type, level);
    if page_type == 4 { set_word(page, 4, 0x4000); }
    set_word(page, 6, unit.1);
    page[8..22].copy_from_slice(bytes.get(52..66)?);
    page[24..28].copy_from_slice(&unit.0.to_le_bytes());
    page[32..36].copy_from_slice(&id.1.to_le_bytes());
    set_word(page, 36, id.0);
    if page_type == 10 {
        // An IAM page is born with its two records: the header, with the first page of the range, and the bitmap.
        set_word(page, 22, 2);
        for (at, value) in [(28, 6), (30, 8182), (8190, 96), (8188, 190), (98, 94), (192, 7992)] { set_word(page, at, value); }
        page[136..142].copy_from_slice(bytes.get(68..74)?);
    } else {
        set_word(page, 28, (SQL_PAGE_SIZE - PAGE_HEADER) as u16);
        set_word(page, 30, PAGE_HEADER as u16);
    }
    Some(())
}

/// Fragments of a row: pairs of old and new offsets, lengths of the old fragments, the key, lock
/// information, then the old and the new bytes of each fragment.
fn modify_columns(bytes: &[u8], page: &mut Page, slot: usize, undo: bool) -> Option<()> {
    let parts = segments(bytes)?;
    let (offsets, lengths, pairs) = (parts.first()?.as_chunks::<4>().0, parts.get(1)?.as_chunks::<2>().0, parts.get(4..)?);
    if offsets.is_empty() || lengths.len() != offsets.len() || pairs.len() != 2 * offsets.len() { return None; }
    let old = logical(page, slot)?;
    let (mut new, mut copied) = (Vec::with_capacity(old.len()), 0);
    for (i, (offset, length)) in offsets.iter().zip(lengths).enumerate() {
        let logged = (pairs[2 * i].get(..usize::from(word(length, 0)?))?, usize::from(word(offset, 0)?));
        let written = (pairs[2 * i + 1], usize::from(word(offset, 2)?));
        let ((before, from), (after, to)) = if undo { (written, logged) } else { (logged, written) };
        new.extend_from_slice(old.get(copied..from)?);
        if new.len() != to || old.get(from..from + before.len())? != before { return None; }
        new.extend_from_slice(after);
        copied = from + before.len();
    }
    new.extend_from_slice(old.get(copied..)?);
    put_row(page, slot, &stored(page, &new)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(hex: &str) -> Vec<u8> {
        hex.as_bytes().as_chunks::<2>().0.iter().map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()
        }).collect()
    }

    #[test]
    fn modifies_logged_column_fragments_in_both_directions() {
        // v25/update_no_lugar, 30:4e60:9, page 1:458 slot 15.
        let bytes = from_hex(concat!(
            "00003e0030000000604e000008000204d6070000000006025804000001000f00f700000030000000604e00000800000100008f0000000001000000000000",
            "08000800040008001a00030003000100010009000900150015000300010016100000000100000101000c0000f01ab84a0000010200040204000af07ed88b2b233a31400d03e0c0a39b2b20672a4321976e07",
        ));
        let record = Record::new((0x30, 0x4e60, 9), &bytes).unwrap();
        let mut page = [0; SQL_PAGE_SIZE];
        page[1] = 1;
        set_word(&mut page, 22, 16);
        set_word(&mut page, 30, 2030);
        set_word(&mut page, slot_at(15).unwrap(), 1893);
        let prefix = from_hex("300018001000000001400d03000000000000a60e0020490b05000002003f008100");
        page[1893..1893 + prefix.len()].copy_from_slice(&prefix);
        apply(record, &mut page, false).unwrap();
        assert_eq!(page[1902..1905], [0xc0, 0xa3, 0x9b]);
        assert_eq!(page[1914], 0x21);
        unapply(record, &mut page, None).unwrap();
        assert_eq!(&page[1893..1893 + prefix.len()], prefix);
        assert!(unapply(record, &mut page, None).is_none());
    }

    #[test]
    fn adjusts_pfs_with_the_logged_before_image() {
        // v25/delete_confirmado, 30:4e48:e9, page 1:1.
        let bytes = from_hex("000034000000000000000000000000000000000000000a0b01000000010000006300000030000000484e0000ce0000007c044344");
        let record = Record::new((0x30, 0x4e48, 0xe9), &bytes).unwrap();
        let mut page = [0; SQL_PAGE_SIZE];
        page[1] = 11;
        page[1244] = 0x44;
        apply(record, &mut page, false).unwrap();
        assert_eq!(page[1244], 0x43);
        assert!(apply(record, &mut page, false).is_none());
    }

    #[test]
    fn adjusts_gam_bit_at_the_logged_offset() {
        // v25/create_table, 30:4e88:6e, confirmado no MDF depois do REDO.
        let bytes = from_hex("0000360030000000884e00006d000200da0700000000070802000000010001001001000030000000782300005c000001140401000000010000009b9c");
        let record = Record::new((0x30, 0x4e88, 0x6e), &bytes).unwrap();
        let mut page = [0; SQL_PAGE_SIZE];
        page[1] = 8;
        set_word(&mut page, 22, 2);
        set_word(&mut page, 30, 8182);
        set_word(&mut page, 8190, 96);
        set_word(&mut page, 8188, 190);
        set_word(&mut page, 192, 7992);
        page[320] = 0xff;
        apply(record, &mut page, false).unwrap();
        assert_eq!(page[320], 0xef);
        assert!(apply(record, &mut page, false).is_none());
        unapply(record, &mut page, None).unwrap();
        assert_eq!(page[320], 0xff);
    }

    /// Heap page with one row in `slot`; the lower slots are empty.
    fn heap_page(slot: usize, row: &[u8]) -> Page {
        let mut page = [0; SQL_PAGE_SIZE];
        page[1] = 1;
        set_word(&mut page, 28, (SQL_PAGE_SIZE - PAGE_HEADER) as u16);
        set_word(&mut page, 30, PAGE_HEADER as u16);
        insert_row(&mut page, slot, row, false).unwrap();
        page
    }

    #[test]
    fn versioned_delete_of_a_forwarded_row_leaves_a_stub_and_only_there() {
        // v25/versao_de_linha, 30:5268:69: flag 0x400, but the row was not forwarded (0x70).
        let bytes = from_hex(concat!(
            "00003e00300000006852000068000204d8070000000003017f04000001001400f80000003000000068520000010000010000900000000001010000040c000200",
            "2600140070000c005e010000ac0d000003000001001800637572746f3923000003001900d80700000000c2b40101000c00006263a04c00000102000402030004",
        ));
        let record = Record::new((0x30, 0x5268, 0x69), &bytes).unwrap();
        let image = segments(&bytes).unwrap()[0].to_vec();
        let mut page = heap_page(20, &image);
        let before = page;
        apply(record, &mut page, false).unwrap();
        assert_eq!(row_offset(&page, 20), Some(0));
        unapply(record, &mut page, None).unwrap();
        assert_eq!(row(&page, 20), row(&before, 20));

        // Stub logged by the next delete of the same transaction, 30:5268:23.
        let mut forwarded = image.clone();
        forwarded[0] = 0x72;
        let end = forwarded.len() - VERSION_TAG;
        forwarded.splice(end..end, from_hex("00047804000001002200"));
        let stub = version_stub(&bytes, &forwarded).unwrap();
        assert_eq!(stub[..18], from_hex("620104000100128000047804000001002200"));
        assert_eq!(data_row_length(&stub), Some(stub.len()));
    }

    #[test]
    fn a_key_that_can_be_read_in_two_ways_matches_only_its_row() {
        // v16/update_no_lugar_aberto, 27:31d8:21: Id 40 also reads as 40 columns and no fixed bytes.
        let key = from_hex("1628000000010000");
        let row = |id: u8| [&[0x10, 0, 8, 0, id, 0, 0, 0][..], &[1, 0, 0]].concat();
        assert!(has_key(&row(40), &key));
        assert!(!has_key(&row(41), &key));
    }

    #[test]
    fn compensation_removes_only_the_inserted_row() {
        // v25/savepoint, 30:4e60:62, page 1:1156 slot 36.
        let bytes = from_hex("00003e0030000000604e00005f000300d6070000000003018404000001002400f800000030000000604e00006100000100009000000000010100000040000200000000000b6ad3c3");
        let record = Record::new((0x30, 0x4e60, 0x62), &bytes).unwrap();
        let inserted = from_hex("3000080001000000010000");
        let mut undone = bytes[..62].to_vec();
        undone[22] = 2;
        undone.extend([1, 0, inserted.len() as u8, 0, 0, 0]);
        undone.extend(&inserted);
        undone.push(0);
        let mut page = heap_page(36, &from_hex("1000080001000000010000"));
        assert_eq!(same_inserted_row(record, &page, &undone), Some(false));
        page = heap_page(36, &from_hex("1000080002000000010000"));
        assert_eq!(same_inserted_row(record, &page, &undone), Some(false));
        undone[68] = 0x10;
        undone[72] = 2;
        assert_eq!(same_inserted_row(record, &page, &undone), Some(true));
        apply(record, &mut page, true).unwrap();
        assert_eq!(row_offset(&page, 36), Some(0));
    }

    /// Block of 4 KB, stored the way the server does it (parity marks over each sector).
    fn log_block(format: LogFormat, start: Lsn, records: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0] = format.block_version;
        let (mut at, mut offsets) = (format.record_start, Vec::new());
        for record in records {
            offsets.push(at as u16);
            b[at..at + record.len()].copy_from_slice(record);
            at += record.len();
        }
        for offset in offsets.iter().rev() {
            b[at..at + 2].copy_from_slice(&offset.to_le_bytes());
            at += 2;
        }
        for (at, value) in [(2, records.len() as u16), (4, at as u16), (6, 4096), (8, 3), (10, 4096), (20, start.2)] {
            b[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        b[12..16].copy_from_slice(&start.0.to_le_bytes());
        b[16..20].copy_from_slice(&start.1.to_le_bytes());
        for i in 0..8 {
            b[4095 - i] = b[i * 512];
            b[i * 512] = 0x40 | if i == 0 { 0x10 } else { 0 } | if i == 7 { 0x08 } else { 0 };
        }
        b
    }

    fn scan(streams: &[Vec<Vec<u8>>], first: Lsn, end: Lsn) -> CasResult<usize> {
        let format = LogFormat { record_start: 72, block_version: 6, replay: false };
        let mut scanner = LogScanner { format, first, end, next: None, first_seen: false, block: vec![0; MAX_BLOCK] };
        let mut records = 0;
        for blocks in streams {
            let bytes = [vec![0, 0], blocks.concat(), vec![0; 1024]].concat();
            scanner.stream(bytes.len() as u64, &mut bytes.as_slice(), |_| { records += 1; Ok(()) })?;
        }
        scanner.finish().map(|()| records)
    }

    /// v19/diferencial_Esquema: the checkpoint starts in the last block of a virtual log file (29:f78)
    /// and ends in the next one (2a:10), stored as a second stream.
    #[test]
    fn the_log_goes_on_in_the_next_virtual_file_only_at_the_start_of_a_stream() {
        let format = LogFormat { record_start: 72, block_version: 6, replay: false };
        let record = vec![0u8; 32];
        let block = |vlf, number| log_block(format, (vlf, number, 1), std::slice::from_ref(&record));
        let (first, end) = ((0x29, 0xf78, 1), (0x2a, 0x18, 1));
        assert_eq!(scan(&[vec![block(0x29, 0xf78)], vec![block(0x2a, 0x10)]], first, end).unwrap(), 2);
        for wrong in [vec![vec![block(0x29, 0xf78), block(0x2a, 0x10)]], vec![vec![block(0x29, 0xf78)], vec![block(0x2b, 0x10)]], vec![vec![block(0x29, 0xf78)], vec![block(0x2a, 0x11)]]] {
            assert!(scan(&wrong, first, (0x2c, 0, 1)).unwrap_err().to_string().contains("not continuous"));
        }
        let mut encrypted = block(0x29, 0xf78);
        encrypted[8] = 7;
        assert!(matches!(scan(&[vec![encrypted]], first, end), Err(CasError::NotImplemented(why)) if why.contains("TDE")));
    }

    #[test]
    fn only_page_6_of_an_interval_is_the_differential_map() {
        // v16, 27:31e8:2.
        let mut bytes = from_hex("00003600000000000000000000000000000000000000071806000000010001006300000027000000e8310000010000002200010001000000");
        assert!(Record::new((0x27, 0x31e8, 2), &bytes).unwrap().is_differential_map());
        bytes[24] = 1;
        assert!(!Record::new((0x27, 0x31e8, 2), &bytes).unwrap().is_differential_map());
    }
}
