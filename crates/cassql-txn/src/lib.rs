pub mod deadlock;
pub mod lock_manager;
pub mod version_store;

pub use deadlock::{
    DeadlockDetector, DeadlockReport, TxnDeadlockInfo, WaitForGraph, DEADLOCK_PRIORITY_HIGH,
    DEADLOCK_PRIORITY_LOW, DEADLOCK_PRIORITY_NORMAL,
};
pub use lock_manager::{
    LockGrant, LockManager, LockMode, LockResource, LockSnapshot, LockStatus,
    DEFAULT_ESCALATION_THRESHOLD,
};
pub use version_store::{
    is_visible, is_visible_for_snapshot, RowKey, RowVersion, Snapshot, VersionStore,
};

use cassql_core::{CasError, CasResult, IsolationLevel, TxnId};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Lifecycle state of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    Active,
    Committed,
    Aborted,
}

/// SQL Server `XACT_STATE()` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i8)]
pub enum XactState {
    /// -1: Transaction is active but uncommittable (doomed); must be rolled back.
    Uncommittable = -1,
    /// 0: No active user transaction (committed, rolled back, or not found).
    CommittedOrNone = 0,
    /// 1: Transaction is active and committable.
    ActiveCommitable = 1,
}

impl XactState {
    pub fn as_i8(self) -> i8 {
        self as i8
    }
}

/// Saved `(page_id, slot_id, row_bytes)` entry used for transactional DDL rollback.
pub type DdlUndoRow = (u64, u16, Vec<u8>);
/// Saved `(storage_key, rows)` collections used for transactional DDL rollback.
pub type DdlUndoTableRows = Vec<(String, Vec<DdlUndoRow>)>;

/// Logical undo record captured per mutation inside a transaction.
/// Returned in reverse chronological order on `rollback()` and `rollback_to()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoEntry {
    Insert {
        table: String,
        page_id: u64,
        slot_id: u16,
    },
    Update {
        table: String,
        page_id: u64,
        slot_id: u16,
        old_row: Vec<u8>,
    },
    Delete {
        table: String,
        page_id: u64,
        slot_id: u16,
        old_row: Vec<u8>,
    },
    CreateTable {
        schema: String,
        table: String,
    },
    /// Armazenamento (`table` = storage key) que o ALTER TABLE trocou por `schema`, também storage key: fica até o COMMIT, e
    /// desfazer não o toca.
    DropTable {
        schema: String,
        table: String,
        definition_bytes: Vec<u8>,
    },
    /// RT2: DDL transacional. `snaps` = imagens serializadas dos objetos do catalogo antes do DDL;
    /// `rows` = linhas `(page, slot, bytes)` por storage key (so DROP TABLE / sp_rename).
    Ddl {
        snaps: Vec<Vec<u8>>,
        rows: DdlUndoTableRows,
    },
    /// Permissões de um objeto ou schema antes da mudança, no formato do cassql-auth.
    Permissions(String),
    Ledger(LedgerChange),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerChange {
    pub database_id: i32,
    pub table_id: i32,
    pub sequence: i64,
    pub hash: Option<[u8; 32]>,
    pub schema_event: bool,
}

/// Represents an individual transaction managed by `TxnManager`.
#[derive(Debug, Clone)]
pub struct Transaction {
    pub id: TxnId,
    pub state: TxnState,
    pub savepoints: Vec<String>,
    /// Pairs `(savepoint_name, undo_log_len)` aligned with `savepoints`.
    pub savepoint_offsets: Vec<(String, usize)>,
    /// Chronological list of undo operations recorded during this transaction.
    pub undo_log: Vec<UndoEntry>,
    touched_ledger: bool,
    /// Identidade desta transação no livro, quando não é o `id` local.
    ledger_id: Option<u64>,
    /// As linhas do livro já estão no undo: o COMMIT não as prepara de novo.
    ledger_prepared: bool,
    /// SQL Server `@@TRANCOUNT` nesting depth (1 on initial `begin()`, 0 after final commit/rollback).
    pub nesting_level: u32,
    /// Active isolation level for this transaction (default: `IsolationLevel::ReadCommitted`).
    pub isolation_level: IsolationLevel,
    /// SQL Server `XACT_STATE()` value.
    pub xact_state: XactState,
    /// SQL Server `SET XACT_ABORT ON/OFF`.
    pub xact_abort: bool,
    /// SQL Server `SET DEADLOCK_PRIORITY` (-10..=10, default 0).
    pub deadlock_priority: i8,
    /// Transaction-level snapshot captured on start when `isolation_level == IsolationLevel::Snapshot`.
    pub snapshot: Option<Snapshot>,
}

/// Coordinates ACID transactions, SQL Server nesting (`@@TRANCOUNT`), savepoint undo logs,
/// granular locking (`LockManager`), deadlock detection (`DeadlockDetector`), and MVCC
/// row versioning (`VersionStore`) across all 6 SQL Server isolation levels.
pub struct TxnManager {
    next: AtomicU64,
    txns: Arc<Mutex<HashMap<TxnId, Transaction>>>,
    // Alterado sob `txns`: a leitura de undo não percorre o histórico encerrado.
    active: Mutex<HashSet<TxnId>>,
    lock_manager: Arc<LockManager>,
    version_store: Arc<VersionStore>,
}

impl TxnManager {
    pub fn new() -> Self {
        Self::with_components(Arc::new(LockManager::new()), Arc::new(VersionStore::new()))
    }

    pub fn advance_next_id(&self, next: u64) {
        self.next.fetch_max(next, Ordering::Relaxed);
    }

    pub fn local_id_available_for_raft(&self) -> bool {
        self.next.load(Ordering::Relaxed) < cassql_core::det::RAFT_TXN_ID_BASE
    }

    pub fn ledger_changes_for_commit(&self, id: TxnId) -> Vec<LedgerChange> {
        let txns = self.txns.lock().unwrap();
        let Some(txn) = txns.get(&id).filter(|txn| {
            txn.touched_ledger && !txn.ledger_prepared && txn.nesting_level == 1 && txn.xact_state == XactState::ActiveCommitable
        }) else { return Vec::new(); };
        txn.undo_log.iter().filter_map(|entry| match entry {
            UndoEntry::Ledger(change) => Some(*change),
            _ => None,
        }).collect()
    }

    pub fn ledger_id(&self, id: TxnId) -> Option<u64> {
        self.txns.lock().unwrap().get(&id).and_then(|txn| txn.ledger_id)
    }

    pub fn set_ledger_id(&self, id: TxnId, ledger_id: u64) {
        if let Some(txn) = self.txns.lock().unwrap().get_mut(&id) { txn.ledger_id = Some(ledger_id); }
    }

    pub fn mark_ledger_prepared(&self, id: TxnId) {
        if let Some(txn) = self.txns.lock().unwrap().get_mut(&id) { txn.ledger_prepared = true; }
    }

    pub fn active_ledger_in_db(&self, database_id: i32) -> bool {
        self.txns.lock().unwrap().values().any(|txn| txn.state == TxnState::Active && txn.touched_ledger &&
            txn.undo_log.iter().any(|entry| matches!(entry, UndoEntry::Ledger(change) if change.database_id == database_id)))
    }

    pub fn with_components(
        lock_manager: Arc<LockManager>,
        version_store: Arc<VersionStore>,
    ) -> Self {
        Self {
            next: AtomicU64::new(1),
            txns: Arc::new(Mutex::new(HashMap::new())),
            active: Mutex::default(),
            lock_manager,
            version_store,
        }
    }

    pub fn lock_manager(&self) -> &Arc<LockManager> {
        &self.lock_manager
    }

    pub fn version_store(&self) -> &Arc<VersionStore> {
        &self.version_store
    }

    /// Starts a new transaction with default SQL Server settings
    /// (`IsolationLevel::ReadCommitted`, `XACT_ABORT OFF`, `DEADLOCK_PRIORITY NORMAL`).
    pub fn begin(&self) -> TxnId {
        self.begin_with_options(
            IsolationLevel::ReadCommitted,
            false,
            DEADLOCK_PRIORITY_NORMAL,
        )
    }

    /// Starts a new transaction with the specified SQL Server isolation level.
    pub fn begin_with_isolation(&self, isolation_level: IsolationLevel) -> TxnId {
        self.begin_with_options(isolation_level, false, DEADLOCK_PRIORITY_NORMAL)
    }

    /// Starts a new transaction with full SQL Server transaction options.
    pub fn begin_with_options(
        &self,
        isolation_level: IsolationLevel,
        xact_abort: bool,
        deadlock_priority: i8,
    ) -> TxnId {
        let clamped_priority = deadlock_priority.clamp(-10, 10);
        let id = {
            let mut g = self.txns.lock().unwrap();
            let raw = cassql_core::det::raft_transaction_id().unwrap_or_else(|| self.next.fetch_add(1, Ordering::SeqCst));
            let id = TxnId(raw);

            let snapshot = if isolation_level == IsolationLevel::Snapshot {
                let active_at_start: HashSet<TxnId> = g
                    .values()
                    .filter(|t| t.state == TxnState::Active)
                    .map(|t| t.id)
                    .collect();
                Some(Snapshot::at_txn_start(id, active_at_start))
            } else {
                None
            };

            g.insert(
                id,
                Transaction {
                    id,
                    state: TxnState::Active,
                    savepoints: Vec::new(),
                    savepoint_offsets: Vec::new(),
                    undo_log: Vec::new(),
                    touched_ledger: false,
                    ledger_id: None,
                    ledger_prepared: false,
                    nesting_level: 1,
                    isolation_level,
                    xact_state: XactState::ActiveCommitable,
                    xact_abort,
                    deadlock_priority: clamped_priority,
                    snapshot,
                },
            );
            self.active.lock().unwrap().insert(id);
            id
        };

        self.lock_manager.register_txn(id, clamped_priority);
        id
    }

    /// SQL Server nested `BEGIN TRANSACTION`: increments `@@TRANCOUNT` on an active transaction
    /// and returns the new nesting level.
    pub fn begin_nested(&self, id: TxnId) -> CasResult<u32> {
        let mut g = self.txns.lock().unwrap();
        let t = g
            .get_mut(&id)
            .ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        if t.xact_state == XactState::Uncommittable {
            return Err(uncommittable_txn_error());
        }
        t.nesting_level += 1;
        Ok(t.nesting_level)
    }

    /// Returns SQL Server `@@TRANCOUNT` for `id` (0 if committed, aborted, or unknown).
    pub fn trancount(&self, id: TxnId) -> u32 {
        self.txns
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| t.nesting_level)
            .unwrap_or(0)
    }

    /// SQL Server `COMMIT TRANSACTION`:
    /// - If `nesting_level > 1`, decrements `@@TRANCOUNT` without finalizing or releasing locks.
    /// - When `nesting_level` reaches 0, finalizes the commit, marks versions committed, and releases all locks.
    /// - Fails with SQL Server error 3930 if the transaction is `XactState::Uncommittable`.
    pub fn commit(&self, id: TxnId) -> CasResult<()> {
        self.commit_with(id, || Ok(()))
    }

    pub fn commit_with(&self, id: TxnId, persist: impl FnOnce() -> CasResult<()>) -> CasResult<()> {
        let finalized = {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if t.state != TxnState::Active {
                return Err(CasError::Invalid("txn not active".into()));
            }
            if t.xact_state == XactState::Uncommittable {
                return Err(uncommittable_txn_error());
            }

            if t.nesting_level > 1 {
                t.nesting_level -= 1;
                false
            } else {
                persist()?;
                t.nesting_level = 0;
                t.state = TxnState::Committed;
                t.xact_state = XactState::CommittedOrNone;
                t.snapshot = None;
                t.undo_log.clear();
                t.savepoints.clear();
                t.savepoint_offsets.clear();
                self.active.lock().unwrap().remove(&id);
                true
            }
        };

        if finalized {
            self.version_store.mark_committed(id);
            self.lock_manager.release_all(id);
        }
        Ok(())
    }

    /// SQL Server full `ROLLBACK TRANSACTION` (no savepoint name):
    /// - Always rolls back the ENTIRE transaction regardless of `@@TRANCOUNT` and resets `nesting_level` to 0.
    /// - Marks versions aborted, releases all locks, and returns all recorded `UndoEntry`s in reverse order.
    pub fn rollback(&self, id: TxnId) -> CasResult<Vec<UndoEntry>> {
        let mut undo_entries = {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if t.state == TxnState::Committed {
                return Err(CasError::Invalid("cannot rollback committed txn".into()));
            }
            t.state = TxnState::Aborted;
            t.nesting_level = 0;
            t.xact_state = XactState::CommittedOrNone;
            t.snapshot = None;
            t.savepoints.clear();
            t.savepoint_offsets.clear();
            self.active.lock().unwrap().remove(&id);
            std::mem::take(&mut t.undo_log)
        };

        undo_entries.reverse();
        self.version_store.mark_aborted(id);
        self.lock_manager.release_all(id);
        Ok(undo_entries)
    }

    /// SQL Server `SAVE TRANSACTION <name>`: creates a named savepoint at the current undo log position.
    pub fn savepoint(&self, id: TxnId, name: String) -> CasResult<()> {
        let mut g = self.txns.lock().unwrap();
        let t = g
            .get_mut(&id)
            .ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        if t.xact_state == XactState::Uncommittable {
            return Err(uncommittable_txn_error());
        }
        let offset = t.undo_log.len();
        t.savepoints.push(name.clone());
        t.savepoint_offsets.push((name, offset));
        Ok(())
    }

    /// SQL Server `ROLLBACK TRANSACTION <savepoint>`:
    /// - Rolls back ONLY undo entries recorded after the most recent savepoint matching `name`.
    /// - Does NOT decrement `@@TRANCOUNT` (`nesting_level` stays unchanged) and does NOT release locks.
    /// - Reverts the rolled-back row versions in `VersionStore` and returns the undone `UndoEntry`s in reverse order.
    pub fn rollback_to(&self, id: TxnId, name: &str) -> CasResult<Vec<UndoEntry>> {
        let mut to_undo = {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if t.state != TxnState::Active {
                return Err(CasError::Invalid("txn not active".into()));
            }
            if t.xact_state == XactState::Uncommittable {
                return Err(uncommittable_txn_error());
            }
            let pos = t
                .savepoint_offsets
                .iter()
                .rposition(|(s, _)| s == name)
                .ok_or_else(|| CasError::Invalid("savepoint not found".into()))?;

            let undo_offset = t.savepoint_offsets[pos].1;
            t.savepoints.truncate(pos + 1);
            t.savepoint_offsets.truncate(pos + 1);
            t.undo_log.split_off(undo_offset)
        };

        to_undo.reverse();
        for entry in &to_undo {
            match entry {
                UndoEntry::Insert {
                    table,
                    page_id,
                    slot_id,
                } => {
                    let key = RowKey::new(table.clone(), *page_id, *slot_id);
                    self.version_store.revert_insert(&key, id);
                }
                UndoEntry::Update {
                    table,
                    page_id,
                    slot_id,
                    ..
                } => {
                    let key = RowKey::new(table.clone(), *page_id, *slot_id);
                    self.version_store.revert_update(&key, id);
                }
                UndoEntry::Delete {
                    table,
                    page_id,
                    slot_id,
                    ..
                } => {
                    let key = RowKey::new(table.clone(), *page_id, *slot_id);
                    self.version_store.revert_delete(&key, id);
                }
                UndoEntry::CreateTable { .. }
                | UndoEntry::DropTable { .. }
                | UndoEntry::Permissions(_)
                | UndoEntry::Ledger(_)
                | UndoEntry::Ddl { .. } => {}
            }
        }
        Ok(to_undo)
    }

    /// RT2: uma linha mudou de RID (undo de DELETE reinsere, UPDATE realoca): reaponta as entradas
    /// restantes do undo log para o RID novo, senao o undo anterior da mesma linha nao a encontra.
    pub fn remap_undo_rows(&self, id: TxnId, table: &str, old: (u64, u16), new: (u64, u16)) {
        let mut g = self.txns.lock().unwrap();
        let Some(t) = g.get_mut(&id) else { return };
        for e in t.undo_log.iter_mut() {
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

    /// Reaponta todas as linhas movidas durante o rollback em uma passada no undo pendente.
    pub fn remap_undo_rows_with(&self, id: TxnId, mut resolve: impl FnMut(&str, (u64, u16)) -> (u64, u16)) {
        let mut g = self.txns.lock().unwrap();
        let Some(txn) = g.get_mut(&id) else { return };
        for entry in &mut txn.undo_log {
            match entry {
                UndoEntry::Insert { table, page_id, slot_id }
                | UndoEntry::Update { table, page_id, slot_id, .. }
                | UndoEntry::Delete { table, page_id, slot_id, .. } => {
                    (*page_id, *slot_id) = resolve(table, (*page_id, *slot_id));
                }
                _ => {}
            }
        }
    }

    /// Armazenamentos que o COMMIT de `id` deve apagar.
    pub fn dropped_storage(&self, id: TxnId) -> Vec<String> {
        let g = self.txns.lock().unwrap();
        g.get(&id).into_iter().flat_map(|t| &t.undo_log)
            .filter_map(|e| match e {
                UndoEntry::DropTable { table, .. } => Some(table.clone()),
                _ => None,
            })
            .collect()
    }

    /// W4: posição atual do undo log (marca de início de um statement).
    pub fn undo_mark(&self, id: TxnId) -> usize {
        self.txns
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| t.undo_log.len())
            .unwrap_or(0)
    }

    /// W4: desfaz só o que foi registrado depois de `mark` (atomicidade de statement dentro de BEGIN TRAN).
    pub fn rollback_since(&self, id: TxnId, mark: usize) -> CasResult<Vec<UndoEntry>> {
        let mut to_undo = {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if mark >= t.undo_log.len() {
                return Ok(Vec::new());
            }
            t.undo_log.split_off(mark)
        };
        to_undo.reverse();
        Ok(to_undo)
    }

    /// RT2: copia das entradas de undo registradas depois de `mark` (sem remover).
    pub fn undo_since(&self, id: TxnId, mark: usize) -> Vec<UndoEntry> {
        let g = self.txns.lock().unwrap();
        g.get(&id)
            .map(|t| t.undo_log.iter().skip(mark).cloned().collect())
            .unwrap_or_default()
    }

    /// Lê o undo de uma transação ativa sem copiá-lo. O chamador deve manter o heap estável
    /// e não pode chamar novamente o gerenciador de transações dentro da visita.
    pub fn with_active_undo<R>(&self, id: TxnId, visit: impl FnOnce(XactState, u32, &[UndoEntry]) -> R) -> Option<R> {
        let txns = self.txns.lock().unwrap();
        txns.get(&id).filter(|txn| txn.state == TxnState::Active).map(|txn| visit(txn.xact_state, txn.nesting_level, &txn.undo_log))
    }

    /// W4: entradas de undo de TODAS as outras transações ativas (para esconder dados não confirmados
    /// em READ COMMITTED sem bloquear).
    pub fn other_active_undo(&self, except: Option<TxnId>) -> Vec<UndoEntry> {
        let g = self.txns.lock().unwrap();
        let mut out = Vec::new();
        for t in g.values() {
            if t.state == TxnState::Active && Some(t.id) != except {
                out.extend(t.undo_log.iter().cloned());
            }
        }
        out
    }

    /// Undo físico das outras transações, em ordem inversa dentro de cada transação.
    /// O leitor mantém o catálogo preso para que as imagens e o heap correspondam.
    pub fn visit_other_table_undo(&self, except: Option<TxnId>, tables: &[&str], mut visit: impl FnMut(&str, &UndoEntry)) {
        let txns = self.txns.lock().unwrap();
        for id in self.active.lock().unwrap().iter().filter(|&&id| Some(id) != except) {
            for entry in txns[id].undo_log.iter().rev() {
                let table = match entry {
                    UndoEntry::Insert { table, .. } | UndoEntry::Update { table, .. } | UndoEntry::Delete { table, .. }
                        | UndoEntry::DropTable { schema: table, .. } => table.as_str(),
                    _ => continue,
                };
                if tables.contains(&table) { visit(table, entry); }
            }
        }
    }

    /// Outra transação ativa mudou linhas de `table`, ou fez o ALTER TABLE que as regravou ali?
    pub fn others_changed(&self, except: Option<TxnId>, table: &str) -> bool {
        self.txns.lock().unwrap().values().filter(|t| t.state == TxnState::Active && Some(t.id) != except).flat_map(|t| &t.undo_log).any(|e| match e {
            UndoEntry::Insert { table: key, .. } | UndoEntry::Update { table: key, .. } | UndoEntry::Delete { table: key, .. }
                | UndoEntry::DropTable { schema: key, .. } => key == table,
            _ => false,
        })
    }

    /// Appends an `UndoEntry` to an active transaction and increments its deadlock-victim log work counter.
    pub fn record_undo(&self, id: TxnId, entry: UndoEntry) -> CasResult<()> {
        {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if t.state != TxnState::Active {
                return Err(CasError::Invalid("txn not active".into()));
            }
            if t.xact_state == XactState::Uncommittable {
                return Err(uncommittable_txn_error());
            }
            t.touched_ledger |= matches!(entry, UndoEntry::Ledger(_));
            t.undo_log.push(entry);
        }
        self.lock_manager.record_log_work(id, 1);
        Ok(())
    }

    /// Returns the current lifecycle state of `id`.
    pub fn state(&self, id: TxnId) -> Option<TxnState> {
        self.txns.lock().unwrap().get(&id).map(|t| t.state)
    }

    /// Returns a cloned snapshot of the `Transaction` metadata if present.
    pub fn get_transaction(&self, id: TxnId) -> Option<Transaction> {
        self.txns.lock().unwrap().get(&id).cloned()
    }

    /// Returns SQL Server `XACT_STATE()` for `id`.
    pub fn xact_state(&self, id: TxnId) -> XactState {
        self.txns
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| t.xact_state)
            .unwrap_or(XactState::CommittedOrNone)
    }

    /// Configures `SET XACT_ABORT ON/OFF` for an active transaction.
    pub fn set_xact_abort(&self, id: TxnId, enabled: bool) -> CasResult<()> {
        let mut g = self.txns.lock().unwrap();
        let t = g
            .get_mut(&id)
            .ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        t.xact_abort = enabled;
        Ok(())
    }

    /// Notifies `TxnManager` that a runtime statement error occurred inside `id`.
    /// When `SET XACT_ABORT ON`, transitions the active transaction to `XactState::Uncommittable`.
    pub fn record_error(&self, id: TxnId) {
        let mut g = self.txns.lock().unwrap();
        if let Some(t) = g.get_mut(&id) {
            if t.state == TxnState::Active && t.xact_abort {
                t.xact_state = XactState::Uncommittable;
            }
        }
    }

    /// Explicitly marks an active transaction as doomed / `XactState::Uncommittable`.
    pub fn mark_uncommittable(&self, id: TxnId) -> CasResult<()> {
        let mut g = self.txns.lock().unwrap();
        let t = g
            .get_mut(&id)
            .ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        t.xact_state = XactState::Uncommittable;
        Ok(())
    }

    /// Updates `SET TRANSACTION ISOLATION LEVEL` on an active transaction.
    pub fn set_isolation_level(&self, id: TxnId, level: IsolationLevel) -> CasResult<()> {
        let mut g = self.txns.lock().unwrap();
        let active_at_start: Option<HashSet<TxnId>> = if level == IsolationLevel::Snapshot {
            Some(
                g.values()
                    .filter(|t| t.state == TxnState::Active && t.id != id)
                    .map(|t| t.id)
                    .collect(),
            )
        } else {
            None
        };
        let t = g
            .get_mut(&id)
            .ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        t.isolation_level = level;
        if let Some(active) = active_at_start {
            if t.snapshot.is_none() {
                let hwm = self.next.load(Ordering::SeqCst);
                t.snapshot = Some(Snapshot::at_statement(id, hwm, active));
            }
        }
        Ok(())
    }

    /// Returns the isolation level of `id`.
    pub fn isolation_level(&self, id: TxnId) -> Option<IsolationLevel> {
        self.txns
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| t.isolation_level)
    }

    /// Updates `SET DEADLOCK_PRIORITY` (-10..=10) for `id`.
    pub fn set_deadlock_priority(&self, id: TxnId, priority: i8) -> CasResult<()> {
        let clamped = priority.clamp(-10, 10);
        {
            let mut g = self.txns.lock().unwrap();
            let t = g
                .get_mut(&id)
                .ok_or_else(|| CasError::NotFound("txn".into()))?;
            if t.state != TxnState::Active {
                return Err(CasError::Invalid("txn not active".into()));
            }
            t.deadlock_priority = clamped;
        }
        self.lock_manager.set_deadlock_priority(id, clamped);
        Ok(())
    }

    /// Returns all currently active transaction IDs.
    pub fn active_txns(&self) -> Vec<TxnId> {
        let mut ids: Vec<TxnId> = self.active.lock().unwrap().iter().copied().collect();
        ids.sort_by_key(|t| t.0);
        ids
    }

    /// Captures a statement-level MVCC snapshot (used by `ReadCommittedSnapshot`).
    pub fn take_statement_snapshot(&self, txn_id: TxnId) -> Snapshot {
        let g = self.txns.lock().unwrap();
        let hwm = self.next.load(Ordering::SeqCst);
        let active_at_start: HashSet<TxnId> = g
            .values()
            .filter(|t| t.state == TxnState::Active && t.id != txn_id)
            .map(|t| t.id)
            .collect();
        Snapshot::at_statement(txn_id, hwm, active_at_start)
    }

    /// Reads a row under `txn_id`'s configured `IsolationLevel`, coordinating `LockManager`
    /// and `VersionStore` according to SQL Server semantics:
    /// - `ReadUncommitted`: no shared lock; reads latest uncommitted version (dirty read allowed).
    /// - `ReadCommitted`: acquires IS(table) + S(row), reads latest committed/own version, immediately releases S(row).
    /// - `RepeatableRead`: acquires IS(table) + S(row) and holds until commit/rollback.
    /// - `Serializable`: acquires IS(table) + S(row) and holds until commit/rollback.
    /// - `Snapshot`: lock-free MVCC read using the transaction-start snapshot.
    /// - `ReadCommittedSnapshot`: lock-free MVCC read using a fresh statement-level snapshot.
    pub fn read_row(
        &self,
        txn_id: TxnId,
        key: &RowKey,
        timeout_ms: u64,
    ) -> CasResult<Option<Vec<u8>>> {
        let (level, snapshot) = self.require_active_txn(txn_id)?;

        match level {
            IsolationLevel::ReadUncommitted => {
                Ok(self.version_store.read_latest_uncommitted(key))
            }
            IsolationLevel::ReadCommitted => {
                let table_res = LockResource::Table(key.table.clone());
                let row_res = LockResource::Row(key.table.clone(), key.page_id, key.slot_id);
                self.lock_manager
                    .acquire(txn_id, table_res, LockMode::IntentShared, timeout_ms)?;
                let grant = self.lock_manager.acquire(
                    txn_id,
                    row_res.clone(),
                    LockMode::Shared,
                    timeout_ms,
                )?;
                let data = self
                    .version_store
                    .read_latest_committed_or_own(key, txn_id);
                // Under ReadCommitted, release short-duration S row lock immediately after reading
                // (unless the transaction already held a stronger lock or escalated).
                if !grant.reentrant && !grant.escalated {
                    self.lock_manager.release(txn_id, &row_res);
                }
                Ok(data)
            }
            IsolationLevel::RepeatableRead | IsolationLevel::Serializable => {
                let table_res = LockResource::Table(key.table.clone());
                let row_res = LockResource::Row(key.table.clone(), key.page_id, key.slot_id);
                self.lock_manager
                    .acquire(txn_id, table_res, LockMode::IntentShared, timeout_ms)?;
                self.lock_manager
                    .acquire(txn_id, row_res, LockMode::Shared, timeout_ms)?;
                Ok(self
                    .version_store
                    .read_latest_committed_or_own(key, txn_id))
            }
            IsolationLevel::Snapshot => {
                let snap = snapshot.ok_or_else(|| {
                    CasError::Invalid("snapshot missing for SNAPSHOT transaction".into())
                })?;
                Ok(self.version_store.read_visible(key, &snap))
            }
            IsolationLevel::ReadCommittedSnapshot => {
                let snap = self.take_statement_snapshot(txn_id);
                Ok(self.version_store.read_visible(key, &snap))
            }
        }
    }

    /// Performs an isolation-aware range scan on `table` over `[range_start, range_end]`.
    /// Under `IsolationLevel::Serializable`, acquires a `RangeS_S` key-range lock held until
    /// commit/rollback to prevent phantom inserts.
    pub fn scan_range(
        &self,
        txn_id: TxnId,
        table: &str,
        range_start: &str,
        range_end: &str,
        timeout_ms: u64,
    ) -> CasResult<Vec<(RowKey, Vec<u8>)>> {
        let (level, snapshot) = self.require_active_txn(txn_id)?;

        match level {
            IsolationLevel::ReadUncommitted => {
                Ok(self.version_store.scan_table_uncommitted(table))
            }
            IsolationLevel::ReadCommitted => {
                let table_res = LockResource::Table(table.to_string());
                self.lock_manager
                    .acquire(txn_id, table_res, LockMode::IntentShared, timeout_ms)?;
                let rows = self
                    .version_store
                    .scan_table_committed_or_own(table, txn_id);
                for (k, _) in &rows {
                    let row_res = LockResource::Row(k.table.clone(), k.page_id, k.slot_id);
                    let g = self.lock_manager.acquire(
                        txn_id,
                        row_res.clone(),
                        LockMode::Shared,
                        timeout_ms,
                    )?;
                    if !g.reentrant && !g.escalated {
                        self.lock_manager.release(txn_id, &row_res);
                    }
                }
                Ok(self
                    .version_store
                    .scan_table_committed_or_own(table, txn_id))
            }
            IsolationLevel::RepeatableRead => {
                let table_res = LockResource::Table(table.to_string());
                self.lock_manager
                    .acquire(txn_id, table_res, LockMode::IntentShared, timeout_ms)?;
                let rows = self
                    .version_store
                    .scan_table_committed_or_own(table, txn_id);
                for (k, _) in &rows {
                    let row_res = LockResource::Row(k.table.clone(), k.page_id, k.slot_id);
                    self.lock_manager
                        .acquire(txn_id, row_res, LockMode::Shared, timeout_ms)?;
                }
                Ok(rows)
            }
            IsolationLevel::Serializable => {
                let table_res = LockResource::Table(table.to_string());
                let range_res = LockResource::KeyRange(
                    table.to_string(),
                    range_start.to_string(),
                    range_end.to_string(),
                );
                self.lock_manager
                    .acquire(txn_id, table_res, LockMode::IntentShared, timeout_ms)?;
                self.lock_manager
                    .acquire(txn_id, range_res, LockMode::RangeS_S, timeout_ms)?;
                Ok(self
                    .version_store
                    .scan_table_committed_or_own(table, txn_id))
            }
            IsolationLevel::Snapshot => {
                let snap = snapshot.ok_or_else(|| {
                    CasError::Invalid("snapshot missing for SNAPSHOT transaction".into())
                })?;
                Ok(self.version_store.scan_table_visible(table, &snap))
            }
            IsolationLevel::ReadCommittedSnapshot => {
                let snap = self.take_statement_snapshot(txn_id);
                Ok(self.version_store.scan_table_visible(table, &snap))
            }
        }
    }

    /// Inserts a row under `txn_id`:
    /// - Acquires `IX` on table, optional `RangeI_N` on `range_key` (for serializable phantom protection),
    ///   and `X` on row.
    /// - Stores the new version in `VersionStore` and records `UndoEntry::Insert`.
    pub fn insert_row(
        &self,
        txn_id: TxnId,
        key: RowKey,
        row_bytes: Vec<u8>,
        range_key: Option<(&str, &str)>,
        timeout_ms: u64,
    ) -> CasResult<()> {
        let _ = self.require_committable_txn(txn_id)?;

        let table_res = LockResource::Table(key.table.clone());
        self.lock_manager
            .acquire(txn_id, table_res, LockMode::IntentExclusive, timeout_ms)?;

        if let Some((lo, hi)) = range_key {
            let range_res = LockResource::KeyRange(
                key.table.clone(),
                lo.to_string(),
                hi.to_string(),
            );
            self.lock_manager
                .acquire(txn_id, range_res, LockMode::RangeI_N, timeout_ms)?;
        }

        let row_res = LockResource::Row(key.table.clone(), key.page_id, key.slot_id);
        self.lock_manager
            .acquire(txn_id, row_res, LockMode::Exclusive, timeout_ms)?;

        self.version_store
            .insert_version(key.clone(), txn_id, row_bytes);
        self.record_undo(
            txn_id,
            UndoEntry::Insert {
                table: key.table,
                page_id: key.page_id,
                slot_id: key.slot_id,
            },
        )?;
        Ok(())
    }

    /// Updates a row under `txn_id`:
    /// - Acquires `IX` on table and `X` on row.
    /// - Under `IsolationLevel::Snapshot`, checks for write-write conflicts (raising SQL error 3960
    ///   and marking the transaction uncommittable on conflict).
    /// - Appends new version to `VersionStore` and records `UndoEntry::Update`.
    pub fn update_row(
        &self,
        txn_id: TxnId,
        key: RowKey,
        new_row_bytes: Vec<u8>,
        timeout_ms: u64,
    ) -> CasResult<Option<Vec<u8>>> {
        let (level, snapshot) = self.require_committable_txn(txn_id)?;

        let table_res = LockResource::Table(key.table.clone());
        let row_res = LockResource::Row(key.table.clone(), key.page_id, key.slot_id);
        self.lock_manager
            .acquire(txn_id, table_res, LockMode::IntentExclusive, timeout_ms)?;
        self.lock_manager
            .acquire(txn_id, row_res, LockMode::Exclusive, timeout_ms)?;

        let snap_ref = if level == IsolationLevel::Snapshot {
            snapshot.as_ref()
        } else {
            None
        };

        let res = self
            .version_store
            .update_version(key.clone(), txn_id, new_row_bytes, snap_ref);
        match res {
            Ok(old_row) => {
                if let Some(ref old_bytes) = old_row {
                    self.record_undo(
                        txn_id,
                        UndoEntry::Update {
                            table: key.table,
                            page_id: key.page_id,
                            slot_id: key.slot_id,
                            old_row: old_bytes.clone(),
                        },
                    )?;
                }
                Ok(old_row)
            }
            Err(e) => {
                if matches!(e, CasError::Sql { number: 3960, .. }) {
                    let _ = self.mark_uncommittable(txn_id);
                } else {
                    self.record_error(txn_id);
                }
                Err(e)
            }
        }
    }

    /// Deletes a row under `txn_id`:
    /// - Acquires `IX` on table and `X` on row.
    /// - Under `IsolationLevel::Snapshot`, checks for write-write conflicts (SQL error 3960).
    /// - Marks version deleted in `VersionStore` and records `UndoEntry::Delete`.
    pub fn delete_row(
        &self,
        txn_id: TxnId,
        key: RowKey,
        timeout_ms: u64,
    ) -> CasResult<Option<Vec<u8>>> {
        let (level, snapshot) = self.require_committable_txn(txn_id)?;

        let table_res = LockResource::Table(key.table.clone());
        let row_res = LockResource::Row(key.table.clone(), key.page_id, key.slot_id);
        self.lock_manager
            .acquire(txn_id, table_res, LockMode::IntentExclusive, timeout_ms)?;
        self.lock_manager
            .acquire(txn_id, row_res, LockMode::Exclusive, timeout_ms)?;

        let snap_ref = if level == IsolationLevel::Snapshot {
            snapshot.as_ref()
        } else {
            None
        };

        let res = self
            .version_store
            .delete_version(key.clone(), txn_id, snap_ref);
        match res {
            Ok(old_row) => {
                if let Some(ref old_bytes) = old_row {
                    self.record_undo(
                        txn_id,
                        UndoEntry::Delete {
                            table: key.table,
                            page_id: key.page_id,
                            slot_id: key.slot_id,
                            old_row: old_bytes.clone(),
                        },
                    )?;
                }
                Ok(old_row)
            }
            Err(e) => {
                if matches!(e, CasError::Sql { number: 3960, .. }) {
                    let _ = self.mark_uncommittable(txn_id);
                } else {
                    self.record_error(txn_id);
                }
                Err(e)
            }
        }
    }

    /// Garbage collects obsolete row versions in `VersionStore` safely older than
    /// the oldest active transaction or snapshot horizon.
    pub fn gc_versions(&self) -> usize {
        let oldest_horizon: Option<TxnId> = {
            let g = self.txns.lock().unwrap();
            let mut min_id: Option<u64> = None;
            for t in g.values().filter(|t| t.state == TxnState::Active) {
                min_id = Some(min_id.map_or(t.id.0, |m| m.min(t.id.0)));
                if let Some(ref snap) = t.snapshot {
                    min_id = Some(min_id.map_or(snap.snapshot_txn.0, |m| m.min(snap.snapshot_txn.0)));
                    for &active_t in &snap.active_at_start {
                        min_id = Some(min_id.map_or(active_t.0, |m| m.min(active_t.0)));
                    }
                }
            }
            min_id.map(TxnId)
        };
        self.version_store.gc(oldest_horizon)
    }

    fn require_active_txn(&self, id: TxnId) -> CasResult<(IsolationLevel, Option<Snapshot>)> {
        let g = self.txns.lock().unwrap();
        let t = g.get(&id).ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        Ok((t.isolation_level, t.snapshot.clone()))
    }

    fn require_committable_txn(&self, id: TxnId) -> CasResult<(IsolationLevel, Option<Snapshot>)> {
        let g = self.txns.lock().unwrap();
        let t = g.get(&id).ok_or_else(|| CasError::NotFound("txn".into()))?;
        if t.state != TxnState::Active {
            return Err(CasError::Invalid("txn not active".into()));
        }
        if t.xact_state == XactState::Uncommittable {
            return Err(uncommittable_txn_error());
        }
        Ok((t.isolation_level, t.snapshot.clone()))
    }
}

impl Default for TxnManager {
    fn default() -> Self {
        Self::new()
    }
}

pub fn uncommittable_txn_error() -> CasError {
    CasError::Sql {
        number: 3930,
        message: "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    // =========================================================================
    // 1. Lock Compatibility Matrix, Combine Algebra, Upgrade, Escalation, 1222
    // =========================================================================

    #[test]
    fn lock_compatibility_matrix_symmetry_and_sql_server_rules() {
        use LockMode::*;

        // Full 12x12 symmetry check.
        for a in LockMode::ALL {
            for b in LockMode::ALL {
                assert_eq!(
                    a.is_compatible(b),
                    b.is_compatible(a),
                    "compatibility matrix must be symmetric for {:?} vs {:?}",
                    a,
                    b
                );
            }
        }

        // Core S / U / X rules.
        assert!(Shared.is_compatible(Shared));
        assert!(Shared.is_compatible(Update));
        assert!(!Update.is_compatible(Update));
        assert!(!Shared.is_compatible(Exclusive));
        assert!(!Update.is_compatible(Exclusive));
        assert!(!Exclusive.is_compatible(Exclusive));

        // Intent locks.
        assert!(IntentShared.is_compatible(IntentShared));
        assert!(IntentShared.is_compatible(Shared));
        assert!(IntentShared.is_compatible(Update));
        assert!(IntentShared.is_compatible(IntentExclusive));
        assert!(IntentShared.is_compatible(SharedIntentExclusive));
        assert!(!IntentShared.is_compatible(Exclusive));

        assert!(IntentExclusive.is_compatible(IntentExclusive));
        assert!(!IntentExclusive.is_compatible(Shared));
        assert!(!IntentExclusive.is_compatible(Update));
        assert!(!IntentExclusive.is_compatible(SharedIntentExclusive));
        assert!(!IntentExclusive.is_compatible(Exclusive));

        assert!(SharedIntentExclusive.is_compatible(IntentShared));
        assert!(!SharedIntentExclusive.is_compatible(Shared));
        assert!(!SharedIntentExclusive.is_compatible(IntentExclusive));
        assert!(!SharedIntentExclusive.is_compatible(SharedIntentExclusive));

        // Schema locks: Sch-S compatible with everything except Sch-M; Sch-M conflicts with all.
        for m in LockMode::ALL {
            assert_eq!(
                SchemaStability.is_compatible(m),
                m != SchemaModification,
                "Sch-S vs {:?}",
                m
            );
            assert!(
                !SchemaModification.is_compatible(m),
                "Sch-M must conflict with {:?}",
                m
            );
        }

        // Key-Range locks.
        assert!(RangeS_S.is_compatible(RangeS_S));
        assert!(RangeS_S.is_compatible(RangeS_U));
        assert!(!RangeS_U.is_compatible(RangeS_U));
        assert!(!RangeS_S.is_compatible(RangeI_N));
        assert!(!RangeS_U.is_compatible(RangeI_N));
        assert!(RangeI_N.is_compatible(RangeI_N));
        assert!(RangeI_N.is_compatible(Exclusive));
        assert!(!RangeX_X.is_compatible(RangeS_S));
        assert!(!RangeX_X.is_compatible(RangeI_N));
        assert!(!RangeX_X.is_compatible(Shared));
        assert!(RangeX_X.is_compatible(SchemaStability));
    }

    #[test]
    fn lock_combine_soundness_exhaustive() {
        for a in LockMode::ALL {
            for b in LockMode::ALL {
                let c = a.combine(b);
                assert!(c.subsumes(a), "{:?}.combine({:?})={:?} must subsume {:?}", a, b, c, a);
                assert!(c.subsumes(b), "{:?}.combine({:?})={:?} must subsume {:?}", a, b, c, b);
                for m in LockMode::ALL {
                    if c.is_compatible(m) {
                        assert!(a.is_compatible(m) && b.is_compatible(m));
                    }
                }
            }
        }
        assert_eq!(LockMode::Shared.combine(LockMode::Exclusive), LockMode::Exclusive);
        assert_eq!(LockMode::Update.combine(LockMode::Exclusive), LockMode::Exclusive);
        assert_eq!(
            LockMode::Shared.combine(LockMode::IntentExclusive),
            LockMode::SharedIntentExclusive
        );
    }

    #[test]
    fn reentrant_lock_acquisition_and_ref_count_release() {
        let lm = LockManager::new();
        let res = LockResource::Row("users".into(), 1, 1);
        let t1 = TxnId(1);
        let t2 = TxnId(2);

        let g1 = lm.acquire(t1, res.clone(), LockMode::Shared, 500).unwrap();
        assert!(!g1.reentrant);
        assert!(!g1.upgraded);

        let g2 = lm.acquire(t1, res.clone(), LockMode::Shared, 500).unwrap();
        assert!(g2.reentrant);

        // First release decrements ref_count 2 -> 1; lock is still held so T2 X times out.
        assert!(lm.release(t1, &res));
        let err = lm.acquire(t2, res.clone(), LockMode::Exclusive, 40).unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 1222, .. }));

        // Second release frees the lock so T2 X succeeds immediately.
        assert!(lm.release(t1, &res));
        let g3 = lm.acquire(t2, res.clone(), LockMode::Exclusive, 500).unwrap();
        assert_eq!(g3.mode, LockMode::Exclusive);

        // Re-acquiring S while holding X is reentrant and preserves X.
        let g4 = lm.acquire(t2, res.clone(), LockMode::Shared, 500).unwrap();
        assert!(g4.reentrant);
        assert_eq!(g4.mode, LockMode::Exclusive);
        lm.release_all(t2);
    }

    #[test]
    fn lock_upgrade_s_and_u_to_x_including_concurrent_wait() {
        let lm = Arc::new(LockManager::new());
        let res = LockResource::Row("accounts".into(), 2, 7);
        let t1 = TxnId(1);
        let t2 = TxnId(2);

        // Single-txn S -> U -> X upgrade.
        lm.acquire(t1, res.clone(), LockMode::Shared, 500).unwrap();
        let gu = lm.acquire(t1, res.clone(), LockMode::Update, 500).unwrap();
        assert!(gu.upgraded);
        assert_eq!(gu.mode, LockMode::Update);
        let gx = lm.acquire(t1, res.clone(), LockMode::Exclusive, 500).unwrap();
        assert!(gx.upgraded);
        assert_eq!(gx.mode, LockMode::Exclusive);
        lm.release_all(t1);

        // Concurrent upgrade: T1 and T2 both hold S; T1 waits to upgrade to X until T2 releases.
        lm.acquire(t1, res.clone(), LockMode::Shared, 500).unwrap();
        lm.acquire(t2, res.clone(), LockMode::Shared, 500).unwrap();

        let lm2 = Arc::clone(&lm);
        let res2 = res.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            lm2.release(t2, &res2);
        });

        let upgraded = lm.acquire(t1, res.clone(), LockMode::Exclusive, 2000).unwrap();
        assert!(upgraded.upgraded);
        assert_eq!(upgraded.mode, LockMode::Exclusive);
        handle.join().unwrap();
        lm.release_all(t1);
    }

    #[test]
    fn lock_timeout_returns_sql_error_1222() {
        let lm = LockManager::new();
        let res = LockResource::Page("ledger".into(), 42);
        let t1 = TxnId(10);
        let t2 = TxnId(11);

        lm.acquire(t1, res.clone(), LockMode::Exclusive, 500).unwrap();

        let start = Instant::now();
        let err = lm.acquire(t2, res.clone(), LockMode::Shared, 60).unwrap_err();
        let elapsed = start.elapsed();

        assert!(
            matches!(err, CasError::Sql { number: 1222, .. }),
            "expected error 1222, got {:?}",
            err
        );
        assert!(
            elapsed >= Duration::from_millis(50),
            "timeout returned too early: {:?}",
            elapsed
        );
        lm.release_all(t1);
    }

    #[test]
    fn lock_escalation_shared_and_exclusive_and_skip_on_conflict() {
        let lm = LockManager::with_escalation_threshold(4);
        let t1 = TxnId(1);
        let t2 = TxnId(2);
        let t3 = TxnId(3);

        // 1. Shared lock escalation on "orders".
        for slot in 0..3 {
            let g = lm
                .acquire(t1, LockResource::Row("orders".into(), 1, slot), LockMode::Shared, 500)
                .unwrap();
            assert!(!g.escalated);
        }
        let g4 = lm
            .acquire(t1, LockResource::Row("orders".into(), 1, 3), LockMode::Shared, 500)
            .unwrap();
        assert!(g4.escalated);
        assert_eq!(g4.resource, LockResource::Table("orders".into()));
        assert_eq!(g4.mode, LockMode::Shared);

        // Active locks for T1 should now be just the escalated Table("orders") S lock.
        let locks_t1: Vec<_> = lm
            .active_locks()
            .into_iter()
            .filter(|l| l.txn_id == t1)
            .collect();
        assert_eq!(locks_t1.len(), 1);
        assert_eq!(locks_t1[0].resource, LockResource::Table("orders".into()));
        assert_eq!(locks_t1[0].mode, LockMode::Shared);

        // Subsequent row S lock on "orders" is immediately covered by the escalated table lock.
        let g5 = lm
            .acquire(t1, LockResource::Row("orders".into(), 1, 99), LockMode::Shared, 500)
            .unwrap();
        assert!(g5.escalated);
        assert!(g5.reentrant);
        lm.release_all(t1);

        // 2. Exclusive lock escalation on "invoices".
        for slot in 0..3 {
            lm.acquire(t2, LockResource::Row("invoices".into(), 1, slot), LockMode::Exclusive, 500)
                .unwrap();
        }
        let gx = lm
            .acquire(t2, LockResource::Row("invoices".into(), 1, 3), LockMode::Exclusive, 500)
            .unwrap();
        assert!(gx.escalated);
        assert_eq!(gx.resource, LockResource::Table("invoices".into()));
        assert_eq!(gx.mode, LockMode::Exclusive);

        // Another txn cannot acquire S on "invoices" while escalated table X lock is held.
        let blocked = lm
            .acquire(t3, LockResource::Table("invoices".into()), LockMode::Shared, 30)
            .unwrap_err();
        assert!(matches!(blocked, CasError::Sql { number: 1222, .. }));
        lm.release_all(t2);

        // 3. Escalation is non-blocking and skipped if another txn conflicts on the table.
        lm.acquire(t3, LockResource::Table("shared_tbl".into()), LockMode::IntentShared, 500)
            .unwrap();
        for slot in 0..5 {
            let g = lm
                .acquire(
                    t1,
                    LockResource::Row("shared_tbl".into(), 1, slot),
                    LockMode::Exclusive,
                    500,
                )
                .unwrap();
            assert!(!g.escalated, "escalation must be skipped when table X conflicts with IS");
        }
        lm.release_all(t1);
        lm.release_all(t3);
    }

    #[test]
    fn applock_and_active_locks_snapshot() {
        let lm = LockManager::new();
        let t1 = TxnId(100);
        let t2 = TxnId(101);
        let app = LockResource::AppLock("nightly_etl".into());

        lm.acquire(t1, app.clone(), LockMode::Exclusive, 500).unwrap();
        let snap = lm.active_locks();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].txn_id, t1);
        assert_eq!(snap[0].resource_type, "APPLICATION");
        assert_eq!(snap[0].mode, LockMode::Exclusive);
        assert_eq!(snap[0].status, LockStatus::Grant);

        let err = lm.acquire(t2, app.clone(), LockMode::Exclusive, 30).unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 1222, .. }));

        lm.release(t1, &app);
        lm.acquire(t2, app.clone(), LockMode::Exclusive, 500).unwrap();
        lm.release_all(t2);
        assert!(lm.active_locks().is_empty());
    }

    #[test]
    fn granular_lock_manager_parallel_independent_rows() {
        let lm = Arc::new(LockManager::new());
        let barrier = Arc::new(Barrier::new(8));
        let holding = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();

        for i in 0..8u16 {
            let lm = Arc::clone(&lm);
            let barrier = Arc::clone(&barrier);
            let holding = Arc::clone(&holding);
            handles.push(thread::spawn(move || {
                let txn = TxnId(i as u64 + 1);
                let res = LockResource::Row("items".into(), 1, i);
                barrier.wait();
                lm.acquire(txn, res.clone(), LockMode::Exclusive, 1000).unwrap();
                // Independent rows: all 8 locks must be held at the same time.
                // Proves concurrency without depending on runner speed.
                holding.fetch_add(1, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while holding.load(Ordering::SeqCst) < 8 {
                    assert!(Instant::now() < deadline, "row locks were serialized");
                    thread::sleep(Duration::from_millis(1));
                }
                lm.release_all(txn);
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert!(lm.active_locks().is_empty());
    }

    // =========================================================================
    // 2. Deadlock Detection (WaitForGraph + Real Multi-Threaded 2-txn & 3-txn)
    // =========================================================================

    #[test]
    fn deadlock_detector_victim_selection_rules() {
        let mut det = DeadlockDetector::new();
        let t1 = TxnId(1);
        let t2 = TxnId(2);
        let t3 = TxnId(3);

        // Rule 1: Lowest priority chosen as victim regardless of age or log work.
        det.register_txn(t1, DEADLOCK_PRIORITY_LOW);
        det.record_log_work(t1, 1000);
        det.register_txn(t2, DEADLOCK_PRIORITY_HIGH);
        det.add_wait(t1, &[t2], "R2");
        det.add_wait(t2, &[t1], "R1");
        let rep = det.detect().unwrap();
        assert_eq!(rep.victim, t1);
        assert_eq!(rep.cycle.len(), 2);

        // Rule 2: Equal priority -> fewest log records chosen as victim.
        let mut det2 = DeadlockDetector::new();
        det2.register_txn(t1, DEADLOCK_PRIORITY_NORMAL);
        det2.record_log_work(t1, 5);
        det2.register_txn(t2, DEADLOCK_PRIORITY_NORMAL);
        det2.record_log_work(t2, 50);
        det2.add_wait(t1, &[t2], "R2");
        det2.add_wait(t2, &[t1], "R1");
        let rep2 = det2.detect().unwrap();
        assert_eq!(rep2.victim, t1);

        // Rule 3: Equal priority & log records -> youngest (highest TxnId) chosen as victim.
        let mut det3 = DeadlockDetector::new();
        det3.register_txn(t1, DEADLOCK_PRIORITY_NORMAL);
        det3.register_txn(t2, DEADLOCK_PRIORITY_NORMAL);
        det3.register_txn(t3, DEADLOCK_PRIORITY_NORMAL);
        det3.add_wait(t1, &[t2], "R2");
        det3.add_wait(t2, &[t3], "R3");
        det3.add_wait(t3, &[t1], "R1");
        let rep3 = det3.detect().unwrap();
        assert_eq!(rep3.victim, t3);
        assert_eq!(rep3.cycle.len(), 3);
    }

    #[test]
    fn multithreaded_two_txn_deadlock_returns_1205_and_survivor_succeeds() {
        let lm = Arc::new(LockManager::new());
        let barrier = Arc::new(Barrier::new(2));
        let r1 = LockResource::Row("bank".into(), 1, 1);
        let r2 = LockResource::Row("bank".into(), 1, 2);

        let lm1 = Arc::clone(&lm);
        let b1 = Arc::clone(&barrier);
        let (r1_a, r2_a) = (r1.clone(), r2.clone());
        let h1 = thread::spawn(move || {
            let t1 = TxnId(1);
            lm1.register_txn(t1, DEADLOCK_PRIORITY_NORMAL);
            lm1.acquire(t1, r1_a, LockMode::Exclusive, 5000).unwrap();
            b1.wait();
            let res = lm1.acquire(t1, r2_a, LockMode::Exclusive, 5000);
            lm1.release_all(t1);
            res
        });

        let lm2 = Arc::clone(&lm);
        let b2 = Arc::clone(&barrier);
        let (r1_b, r2_b) = (r1.clone(), r2.clone());
        let h2 = thread::spawn(move || {
            let t2 = TxnId(2);
            lm2.register_txn(t2, DEADLOCK_PRIORITY_NORMAL);
            lm2.acquire(t2, r2_b, LockMode::Exclusive, 5000).unwrap();
            b2.wait();
            let res = lm2.acquire(t2, r1_b, LockMode::Exclusive, 5000);
            lm2.release_all(t2);
            res
        });

        let start = Instant::now();
        let res1 = h1.join().unwrap();
        let res2 = h2.join().unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "deadlock should be detected immediately, not via 5s timeout (took {:?})",
            elapsed
        );

        let outcomes = [res1, res2];
        let ok_count = outcomes.iter().filter(|r| r.is_ok()).count();
        let dl_count = outcomes
            .iter()
            .filter(|r| matches!(r, Err(CasError::Sql { number: 1205, .. })))
            .count();
        assert_eq!(ok_count, 1, "exactly one transaction must succeed");
        assert_eq!(dl_count, 1, "exactly one transaction must get error 1205");

        let reports = lm.deadlock_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].cycle.len(), 2);
        assert!(lm.active_locks().is_empty());
    }

    #[test]
    fn multithreaded_two_txn_deadlock_respects_priority_for_remote_victim() {
        let lm = Arc::new(LockManager::new());
        let barrier = Arc::new(Barrier::new(2));
        let r1 = LockResource::Row("priority_tbl".into(), 1, 1);
        let r2 = LockResource::Row("priority_tbl".into(), 1, 2);

        let t1 = TxnId(1);
        let t2 = TxnId(2);
        lm.register_txn(t1, DEADLOCK_PRIORITY_LOW);
        lm.register_txn(t2, DEADLOCK_PRIORITY_HIGH);

        let lm1 = Arc::clone(&lm);
        let b1 = Arc::clone(&barrier);
        let (r1_a, r2_a) = (r1.clone(), r2.clone());
        let h1 = thread::spawn(move || {
            lm1.acquire(t1, r1_a, LockMode::Exclusive, 5000).unwrap();
            b1.wait();
            // T1 enters wait FIRST, then T2 completes the cycle and must wake T1 as victim!
            let res = lm1.acquire(t1, r2_a, LockMode::Exclusive, 5000);
            lm1.release_all(t1);
            res
        });

        let lm2 = Arc::clone(&lm);
        let b2 = Arc::clone(&barrier);
        let (r1_b, r2_b) = (r1.clone(), r2.clone());
        let h2 = thread::spawn(move || {
            lm2.acquire(t2, r2_b, LockMode::Exclusive, 5000).unwrap();
            b2.wait();
            thread::sleep(Duration::from_millis(25));
            let res = lm2.acquire(t2, r1_b, LockMode::Exclusive, 5000);
            lm2.release_all(t2);
            res
        });

        let res1 = h1.join().unwrap();
        let res2 = h2.join().unwrap();

        assert!(
            matches!(res1, Err(CasError::Sql { number: 1205, .. })),
            "low-priority T1 must be chosen as deadlock victim, got {:?}",
            res1
        );
        assert!(res2.is_ok(), "high-priority T2 must succeed, got {:?}", res2);
    }

    #[test]
    fn multithreaded_three_txn_deadlock_cycle_returns_1205() {
        let lm = Arc::new(LockManager::new());
        let barrier = Arc::new(Barrier::new(3));
        let r1 = LockResource::Row("ring".into(), 1, 1);
        let r2 = LockResource::Row("ring".into(), 1, 2);
        let r3 = LockResource::Row("ring".into(), 1, 3);

        let specs = [
            (TxnId(1), r1.clone(), r2.clone()),
            (TxnId(2), r2.clone(), r3.clone()),
            (TxnId(3), r3.clone(), r1.clone()),
        ];

        let mut handles = Vec::new();
        for (txn, first, second) in specs {
            let lm = Arc::clone(&lm);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                lm.register_txn(txn, DEADLOCK_PRIORITY_NORMAL);
                lm.acquire(txn, first, LockMode::Exclusive, 5000).unwrap();
                barrier.wait();
                let res = lm.acquire(txn, second, LockMode::Exclusive, 5000);
                lm.release_all(txn);
                res
            }));
        }

        let start = Instant::now();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "3-txn deadlock must resolve immediately"
        );

        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let dl_count = results
            .iter()
            .filter(|r| matches!(r, Err(CasError::Sql { number: 1205, .. })))
            .count();

        assert_eq!(dl_count, 1, "exactly 1 victim in 3-txn ring: {:?}", results);
        assert_eq!(ok_count, 2, "remaining 2 txns must succeed: {:?}", results);
        assert!(lm.deadlock_reports().iter().any(|r| r.cycle.len() == 3));
        assert!(lm.active_locks().is_empty());
    }

    #[test]
    fn multithreaded_conversion_deadlock_s_to_x() {
        let lm = Arc::new(LockManager::new());
        let barrier = Arc::new(Barrier::new(2));
        let row = LockResource::Row("conv".into(), 1, 1);

        let mut handles = Vec::new();
        for id in [1u64, 2u64] {
            let lm = Arc::clone(&lm);
            let barrier = Arc::clone(&barrier);
            let row = row.clone();
            handles.push(thread::spawn(move || {
                let txn = TxnId(id);
                lm.acquire(txn, row.clone(), LockMode::Shared, 5000).unwrap();
                barrier.wait();
                let res = lm.acquire(txn, row, LockMode::Exclusive, 5000);
                lm.release_all(txn);
                res
            }));
        }

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let dl_count = results
            .iter()
            .filter(|r| matches!(r, Err(CasError::Sql { number: 1205, .. })))
            .count();
        assert_eq!(ok_count, 1);
        assert_eq!(dl_count, 1);
    }

    // =========================================================================
    // 3. Nested Transactions (@@TRANCOUNT), Savepoints, Undo Logs, XACT_ABORT
    // =========================================================================

    #[test]
    fn commit_falho_preserva_transacao() {
        let mgr = TxnManager::new();
        let id = mgr.begin();
        mgr.begin_nested(id).unwrap();
        mgr.commit_with(id, || unreachable!()).unwrap();
        assert!(mgr.commit_with(id, || Err(CasError::Storage("fsync".into()))).is_err());
        assert_eq!(mgr.state(id), Some(TxnState::Active));
        assert_eq!(mgr.trancount(id), 1);
        mgr.rollback(id).unwrap();
    }

    #[test]
    fn nested_transactions_trancount_savepoint_partial_vs_full_rollback() {
        let mgr = TxnManager::new();
        let id = mgr.begin();
        assert_eq!(mgr.state(id), Some(TxnState::Active));
        assert_eq!(mgr.trancount(id), 1);
        assert_eq!(mgr.xact_state(id), XactState::ActiveCommitable);

        let u1 = UndoEntry::Insert {
            table: "dbo.t".into(),
            page_id: 1,
            slot_id: 0,
        };
        let u2 = UndoEntry::Update {
            table: "dbo.t".into(),
            page_id: 1,
            slot_id: 0,
            old_row: b"old".to_vec(),
        };
        let u3 = UndoEntry::Delete {
            table: "dbo.t".into(),
            page_id: 1,
            slot_id: 0,
            old_row: b"new".to_vec(),
        };
        let u4 = UndoEntry::CreateTable {
            schema: "dbo".into(),
            table: "temp_x".into(),
        };
        let u5 = UndoEntry::DropTable {
            schema: "dbo".into(),
            table: "legacy".into(),
            definition_bytes: b"ddl".to_vec(),
        };

        mgr.record_undo(id, u1.clone()).unwrap();
        assert_eq!(mgr.begin_nested(id).unwrap(), 2);
        assert_eq!(mgr.trancount(id), 2);

        mgr.savepoint(id, "sp1".into()).unwrap();
        mgr.record_undo(id, u2.clone()).unwrap();
        mgr.record_undo(id, u3.clone()).unwrap();

        // ROLLBACK TRAN sp1: reverts only u3, u2 (reverse order), preserves @@TRANCOUNT == 2!
        let partial_undo = mgr.rollback_to(id, "sp1").unwrap();
        assert_eq!(partial_undo, vec![u3, u2]);
        assert_eq!(mgr.trancount(id), 2);
        assert_eq!(mgr.state(id), Some(TxnState::Active));

        // Inner COMMIT decrements @@TRANCOUNT 2 -> 1 without finalizing!
        mgr.commit(id).unwrap();
        assert_eq!(mgr.trancount(id), 1);
        assert_eq!(mgr.state(id), Some(TxnState::Active));

        // Add another nested level and DDL undo entries, then full ROLLBACK resets @@TRANCOUNT to 0!
        assert_eq!(mgr.begin_nested(id).unwrap(), 2);
        mgr.record_undo(id, u4.clone()).unwrap();
        mgr.record_undo(id, u5.clone()).unwrap();

        let full_undo = mgr.rollback(id).unwrap();
        assert_eq!(full_undo, vec![u5, u4, u1]);
        assert_eq!(mgr.trancount(id), 0);
        assert_eq!(mgr.state(id), Some(TxnState::Aborted));
        assert_eq!(mgr.xact_state(id), XactState::CommittedOrNone);
    }

    #[test]
    fn xact_abort_and_uncommittable_state() {
        let mgr = TxnManager::new();

        // XACT_ABORT OFF: error leaves transaction committable.
        let t_off = mgr.begin_with_options(IsolationLevel::ReadCommitted, false, 0);
        mgr.record_error(t_off);
        assert_eq!(mgr.xact_state(t_off), XactState::ActiveCommitable);
        mgr.commit(t_off).unwrap();
        assert_eq!(mgr.state(t_off), Some(TxnState::Committed));
        assert_eq!(mgr.xact_state(t_off), XactState::CommittedOrNone);

        // XACT_ABORT ON: error dooms transaction to Uncommittable (-1).
        let t_on = mgr.begin_with_options(IsolationLevel::ReadCommitted, true, 0);
        mgr.record_error(t_on);
        assert_eq!(mgr.xact_state(t_on), XactState::Uncommittable);
        assert_eq!(mgr.xact_state(t_on).as_i8(), -1);

        // Attempting to commit an uncommittable transaction returns SQL error 3930.
        let err = mgr.commit(t_on).unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 3930, .. }));

        // Rollback succeeds and resets state.
        mgr.rollback(t_on).unwrap();
        assert_eq!(mgr.state(t_on), Some(TxnState::Aborted));
        assert_eq!(mgr.xact_state(t_on), XactState::CommittedOrNone);
    }

    // =========================================================================
    // 4. MVCC VersionStore Visibility, Snapshot Isolation, Conflict 3960, GC
    // =========================================================================

    #[test]
    fn mvcc_is_visible_standalone_rules() {
        let mut committed = HashSet::new();
        committed.insert(TxnId(1));
        committed.insert(TxnId(3));

        let mut active_at_start = HashSet::new();
        active_at_start.insert(TxnId(3)); // T3 was still active when T5 started!

        let v_committed = RowVersion {
            created_txn: TxnId(1),
            deleted_txn: None,
            row_bytes: b"a".to_vec(),
        };
        let v_active_at_start = RowVersion {
            created_txn: TxnId(3),
            deleted_txn: None,
            row_bytes: b"b".to_vec(),
        };
        let v_own = RowVersion {
            created_txn: TxnId(5),
            deleted_txn: None,
            row_bytes: b"c".to_vec(),
        };
        let v_future = RowVersion {
            created_txn: TxnId(7),
            deleted_txn: None,
            row_bytes: b"d".to_vec(),
        };
        let v_deleted_later = RowVersion {
            created_txn: TxnId(1),
            deleted_txn: Some(TxnId(7)),
            row_bytes: b"e".to_vec(),
        };
        let v_deleted_by_self = RowVersion {
            created_txn: TxnId(1),
            deleted_txn: Some(TxnId(5)),
            row_bytes: b"f".to_vec(),
        };

        committed.insert(TxnId(7));

        assert!(is_visible(&v_committed, TxnId(5), &active_at_start, &committed));
        assert!(!is_visible(&v_active_at_start, TxnId(5), &active_at_start, &committed));
        assert!(is_visible(&v_own, TxnId(5), &active_at_start, &committed));
        assert!(!is_visible(&v_future, TxnId(5), &active_at_start, &committed));
        assert!(is_visible(&v_deleted_later, TxnId(5), &active_at_start, &committed));
        assert!(!is_visible(&v_deleted_by_self, TxnId(5), &active_at_start, &committed));
    }

    #[test]
    fn mvcc_snapshot_isolation_consistent_read_and_conflict_3960() {
        let mgr = TxnManager::new();
        let key = RowKey::new("accounts", 1, 1);

        // Seed initial committed row.
        let t_seed = mgr.begin();
        mgr.insert_row(t_seed, key.clone(), b"balance=100".to_vec(), None, 500)
            .unwrap();
        mgr.commit(t_seed).unwrap();

        // T1 starts under SNAPSHOT isolation and reads initial balance.
        let t1 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        assert_eq!(
            mgr.read_row(t1, &key, 500).unwrap(),
            Some(b"balance=100".to_vec())
        );

        // T2 updates the row and commits while T1 is open.
        let t2 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        mgr.update_row(t2, key.clone(), b"balance=250".to_vec(), 500)
            .unwrap();
        mgr.commit(t2).unwrap();

        // T1 STILL sees its consistent snapshot ("balance=100")!
        assert_eq!(
            mgr.read_row(t1, &key, 500).unwrap(),
            Some(b"balance=100".to_vec())
        );

        // T1 tries to update the same row -> SQL Server error 3960 (Snapshot update conflict)!
        let err = mgr
            .update_row(t1, key.clone(), b"balance=150".to_vec(), 500)
            .unwrap_err();
        assert!(
            matches!(err, CasError::Sql { number: 3960, .. }),
            "expected snapshot conflict error 3960, got {:?}",
            err
        );
        assert_eq!(mgr.xact_state(t1), XactState::Uncommittable);
        assert!(matches!(
            mgr.commit(t1),
            Err(CasError::Sql { number: 3930, .. })
        ));
        mgr.rollback(t1).unwrap();

        // New snapshot transaction T3 sees committed "balance=250".
        let t3 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        assert_eq!(
            mgr.read_row(t3, &key, 500).unwrap(),
            Some(b"balance=250".to_vec())
        );

        // If concurrent writer T4 modifies the row and ABORTS, T3 can still update without 3960!
        let t4 = mgr.begin();
        mgr.update_row(t4, key.clone(), b"balance=999".to_vec(), 500)
            .unwrap();
        mgr.rollback(t4).unwrap();

        mgr.update_row(t3, key.clone(), b"balance=300".to_vec(), 500)
            .unwrap();
        mgr.commit(t3).unwrap();

        let t5 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        assert_eq!(
            mgr.read_row(t5, &key, 500).unwrap(),
            Some(b"balance=300".to_vec())
        );
        mgr.commit(t5).unwrap();
    }

    #[test]
    fn mvcc_rcsi_and_garbage_collection() {
        let mgr = TxnManager::new();
        let key = RowKey::new("products", 1, 1);

        let t0 = mgr.begin();
        mgr.insert_row(t0, key.clone(), b"price=10".to_vec(), None, 500)
            .unwrap();
        mgr.commit(t0).unwrap();

        // T_snap holds a SNAPSHOT at "price=10" to keep old versions pinned during GC.
        let t_snap = mgr.begin_with_isolation(IsolationLevel::Snapshot);

        // T_rcsi uses READ_COMMITTED_SNAPSHOT.
        let t_rcsi = mgr.begin_with_isolation(IsolationLevel::ReadCommittedSnapshot);

        // T_writer updates row (uncommitted).
        let t_writer = mgr.begin();
        mgr.update_row(t_writer, key.clone(), b"price=20".to_vec(), 500)
            .unwrap();

        // RCSI reads without blocking on T_writer's X lock and sees last committed "price=10".
        assert_eq!(
            mgr.read_row(t_rcsi, &key, 100).unwrap(),
            Some(b"price=10".to_vec())
        );

        // T_writer commits.
        mgr.commit(t_writer).unwrap();

        // Next statement under RCSI sees newly committed "price=20"!
        assert_eq!(
            mgr.read_row(t_rcsi, &key, 100).unwrap(),
            Some(b"price=20".to_vec())
        );
        mgr.commit(t_rcsi).unwrap();

        // While t_snap is still active, GC must keep the "price=10" version!
        assert_eq!(mgr.gc_versions(), 0);
        assert_eq!(mgr.version_store().chain_len(&key), 2);
        assert_eq!(
            mgr.read_row(t_snap, &key, 100).unwrap(),
            Some(b"price=10".to_vec())
        );

        // Once t_snap finishes, GC reclaims the obsolete version!
        mgr.commit(t_snap).unwrap();
        let reclaimed = mgr.gc_versions();
        assert_eq!(reclaimed, 1);
        assert_eq!(mgr.version_store().chain_len(&key), 1);
    }

    // =========================================================================
    // 5. Dirty Read / Nonrepeatable Read / Phantom Protection Tests
    // =========================================================================

    #[test]
    fn isolation_dirty_read_uncommitted_vs_read_committed() {
        let mgr = TxnManager::new();
        let key = RowKey::new("inventory", 1, 1);

        let t0 = mgr.begin();
        mgr.insert_row(t0, key.clone(), b"qty=50".to_vec(), None, 500)
            .unwrap();
        mgr.commit(t0).unwrap();

        // T1 modifies row without committing (holds X lock).
        let t1 = mgr.begin();
        mgr.update_row(t1, key.clone(), b"qty=0".to_vec(), 500).unwrap();

        // ReadUncommitted performs a dirty read immediately without blocking.
        let t_ru = mgr.begin_with_isolation(IsolationLevel::ReadUncommitted);
        assert_eq!(
            mgr.read_row(t_ru, &key, 50).unwrap(),
            Some(b"qty=0".to_vec())
        );
        mgr.commit(t_ru).unwrap();

        // ReadCommitted blocks on T1's X lock (prevents dirty read) -> times out with 1222.
        let t_rc = mgr.begin_with_isolation(IsolationLevel::ReadCommitted);
        let err = mgr.read_row(t_rc, &key, 40).unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 1222, .. }));

        // T1 rolls back -> T_rc can now read original committed "qty=50".
        mgr.rollback(t1).unwrap();
        assert_eq!(
            mgr.read_row(t_rc, &key, 500).unwrap(),
            Some(b"qty=50".to_vec())
        );
        mgr.commit(t_rc).unwrap();
    }

    #[test]
    fn isolation_nonrepeatable_read_rc_vs_repeatable_read() {
        let mgr = TxnManager::new();
        let key = RowKey::new("rates", 1, 1);

        let t0 = mgr.begin();
        mgr.insert_row(t0, key.clone(), b"rate=1.0".to_vec(), None, 500)
            .unwrap();
        mgr.commit(t0).unwrap();

        // Under ReadCommitted: S lock is released after read, allowing concurrent update (non-repeatable read).
        let t_rc = mgr.begin_with_isolation(IsolationLevel::ReadCommitted);
        assert_eq!(
            mgr.read_row(t_rc, &key, 500).unwrap(),
            Some(b"rate=1.0".to_vec())
        );

        let t_upd1 = mgr.begin();
        mgr.update_row(t_upd1, key.clone(), b"rate=1.5".to_vec(), 500)
            .unwrap();
        mgr.commit(t_upd1).unwrap();

        assert_eq!(
            mgr.read_row(t_rc, &key, 500).unwrap(),
            Some(b"rate=1.5".to_vec())
        );
        mgr.commit(t_rc).unwrap();

        // Under RepeatableRead: S lock is held until commit, blocking concurrent update!
        let t_rr = mgr.begin_with_isolation(IsolationLevel::RepeatableRead);
        assert_eq!(
            mgr.read_row(t_rr, &key, 500).unwrap(),
            Some(b"rate=1.5".to_vec())
        );

        let t_upd2 = mgr.begin();
        let err = mgr
            .update_row(t_upd2, key.clone(), b"rate=2.0".to_vec(), 40)
            .unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 1222, .. }));

        // Repeatable read still sees "rate=1.5".
        assert_eq!(
            mgr.read_row(t_rr, &key, 500).unwrap(),
            Some(b"rate=1.5".to_vec())
        );
        mgr.commit(t_rr).unwrap();

        // Now t_upd2 succeeds after t_rr commits.
        mgr.update_row(t_upd2, key.clone(), b"rate=2.0".to_vec(), 500)
            .unwrap();
        mgr.commit(t_upd2).unwrap();
    }

    #[test]
    fn isolation_phantom_protection_under_serializable() {
        let mgr = TxnManager::new();
        let existing_key = RowKey::new("orders", 1, 1);

        let t0 = mgr.begin();
        mgr.insert_row(
            t0,
            existing_key.clone(),
            b"order_120".to_vec(),
            Some(("120", "120")),
            500,
        )
        .unwrap();
        mgr.commit(t0).unwrap();

        // T1 scans range [100..200] under Serializable -> acquires RangeS-S lock.
        let t1 = mgr.begin_with_isolation(IsolationLevel::Serializable);
        let rows = mgr.scan_range(t1, "orders", "100", "200", 500).unwrap();
        assert_eq!(rows.len(), 1);

        // T2 tries to insert a phantom key "150" inside [100..200] -> blocked by RangeS-S vs RangeI-N (1222)!
        let t2 = mgr.begin_with_isolation(IsolationLevel::Serializable);
        let phantom_key = RowKey::new("orders", 1, 2);
        let err = mgr
            .insert_row(
                t2,
                phantom_key.clone(),
                b"order_150".to_vec(),
                Some(("150", "150")),
                40,
            )
            .unwrap_err();
        assert!(
            matches!(err, CasError::Sql { number: 1222, .. }),
            "expected phantom insert blocked with 1222, got {:?}",
            err
        );

        // Disjoint key "300" outside [100..200] is NOT blocked!
        let outside_key = RowKey::new("orders", 1, 3);
        mgr.insert_row(
            t2,
            outside_key,
            b"order_300".to_vec(),
            Some(("300", "300")),
            500,
        )
        .unwrap();

        // T1 commits and releases RangeS-S -> now T2 can insert "150"!
        mgr.commit(t1).unwrap();
        mgr.insert_row(
            t2,
            phantom_key,
            b"order_150".to_vec(),
            Some(("150", "150")),
            500,
        )
        .unwrap();
        mgr.commit(t2).unwrap();
    }

    #[test]
    fn savepoint_rollback_reverts_version_store_and_preserves_trancount() {
        let mgr = TxnManager::new();
        let key = RowKey::new("docs", 1, 1);

        let t0 = mgr.begin();
        mgr.insert_row(t0, key.clone(), b"v0".to_vec(), None, 500)
            .unwrap();
        mgr.commit(t0).unwrap();

        let t1 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        mgr.update_row(t1, key.clone(), b"v1".to_vec(), 500).unwrap();
        mgr.begin_nested(t1).unwrap();
        mgr.savepoint(t1, "before_v2".into()).unwrap();
        mgr.update_row(t1, key.clone(), b"v2".to_vec(), 500).unwrap();
        assert_eq!(mgr.read_row(t1, &key, 500).unwrap(), Some(b"v2".to_vec()));

        // Roll back to savepoint -> restores v1 in VersionStore and keeps @@TRANCOUNT == 2.
        let undone = mgr.rollback_to(t1, "before_v2").unwrap();
        assert_eq!(undone.len(), 1);
        assert_eq!(mgr.trancount(t1), 2);
        assert_eq!(mgr.read_row(t1, &key, 500).unwrap(), Some(b"v1".to_vec()));

        // Commit twice (inner + outer) -> v1 is durably visible.
        mgr.commit(t1).unwrap();
        assert_eq!(mgr.state(t1), Some(TxnState::Active));
        mgr.commit(t1).unwrap();
        assert_eq!(mgr.state(t1), Some(TxnState::Committed));

        let t2 = mgr.begin_with_isolation(IsolationLevel::Snapshot);
        assert_eq!(mgr.read_row(t2, &key, 500).unwrap(), Some(b"v1".to_vec()));
        mgr.commit(t2).unwrap();
    }

    #[test]
    fn backward_compatible_txn_manager_api() {
        let mgr = TxnManager::default();
        let id = mgr.begin();
        assert_eq!(mgr.state(id), Some(TxnState::Active));
        mgr.savepoint(id, "s1".to_string()).unwrap();
        mgr.savepoint(id, "s2".to_string()).unwrap();
        mgr.rollback_to(id, "s1").unwrap();
        let txn = mgr.get_transaction(id).unwrap();
        assert_eq!(txn.id, id);
        assert_eq!(txn.state, TxnState::Active);
        assert_eq!(txn.savepoints, vec!["s1".to_string()]);
        mgr.commit(id).unwrap();
        assert_eq!(mgr.state(id), Some(TxnState::Committed));
    }
}
