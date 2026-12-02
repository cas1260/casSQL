use cassql_core::{CasError, CasResult, TxnId};
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

/// Identifies a row slot in storage: `(table, page_id, slot_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RowKey {
    pub table: String,
    pub page_id: u64,
    pub slot_id: u16,
}

impl RowKey {
    pub fn new(table: impl Into<String>, page_id: u64, slot_id: u16) -> Self {
        Self {
            table: table.into(),
            page_id,
            slot_id,
        }
    }
}

impl From<(String, u64, u16)> for RowKey {
    fn from((table, page_id, slot_id): (String, u64, u16)) -> Self {
        Self {
            table,
            page_id,
            slot_id,
        }
    }
}

/// A single version in a row's MVCC version chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowVersion {
    pub created_txn: TxnId,
    pub deleted_txn: Option<TxnId>,
    pub row_bytes: Vec<u8>,
}

/// Point-in-time snapshot used by `IsolationLevel::Snapshot` (transaction-scoped)
/// and `IsolationLevel::ReadCommittedSnapshot` (statement-scoped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Transaction performing the read.
    pub snapshot_txn: TxnId,
    /// Exclusive upper bound: transactions with `txn_id.0 >= high_water_mark` started after this snapshot.
    pub high_water_mark: u64,
    /// Transactions that were active (uncommitted) when this snapshot was taken.
    pub active_at_start: HashSet<TxnId>,
}

impl Snapshot {
    /// Creates a transaction-start snapshot where `snapshot_txn` is also the high-water mark.
    pub fn at_txn_start(snapshot_txn: TxnId, active_at_start: HashSet<TxnId>) -> Self {
        Self {
            snapshot_txn,
            high_water_mark: snapshot_txn.0,
            active_at_start,
        }
    }

    /// Creates a statement-level snapshot (used by RCSI) with an explicit high-water mark.
    pub fn at_statement(
        snapshot_txn: TxnId,
        high_water_mark: u64,
        active_at_start: HashSet<TxnId>,
    ) -> Self {
        Self {
            snapshot_txn,
            high_water_mark,
            active_at_start,
        }
    }

    /// Returns `true` if `txn` was committed before this snapshot was taken (or is `snapshot_txn` itself).
    pub fn txn_visible(&self, txn: TxnId, committed_set: &HashSet<TxnId>) -> bool {
        if txn == self.snapshot_txn || txn.0 == 0 {
            return true;
        }
        txn.0 < self.high_water_mark
            && !self.active_at_start.contains(&txn)
            && committed_set.contains(&txn)
    }

    /// Returns `true` if `txn` started after this snapshot or was active when this snapshot started.
    fn is_concurrent_or_later(&self, txn: TxnId) -> bool {
        txn.0 >= self.high_water_mark || self.active_at_start.contains(&txn)
    }
}

/// Evaluates MVCC snapshot visibility for a `RowVersion` at transaction-start snapshot `snapshot_txn`.
///
/// A version is visible iff:
/// 1. Its creator is visible (`created_txn == snapshot_txn`, or `created_txn == 0`, or
///    `created_txn < snapshot_txn` and not in `active_at_start` and in `committed_set`), AND
/// 2. Its deleter (if any) is NOT visible (`deleted_txn` is `None`, or deleter is not `snapshot_txn`
///    and either started after `snapshot_txn`, was active at start, or is not committed).
pub fn is_visible(
    version: &RowVersion,
    snapshot_txn: TxnId,
    active_at_start: &HashSet<TxnId>,
    committed_set: &HashSet<TxnId>,
) -> bool {
    let snap = Snapshot {
        snapshot_txn,
        high_water_mark: snapshot_txn.0,
        active_at_start: active_at_start.clone(),
    };
    is_visible_for_snapshot(version, &snap, committed_set)
}

/// Evaluates MVCC visibility for an arbitrary `Snapshot` (supports both transaction-level
/// `SNAPSHOT` and statement-level `READ_COMMITTED_SNAPSHOT`).
pub fn is_visible_for_snapshot(
    version: &RowVersion,
    snapshot: &Snapshot,
    committed_set: &HashSet<TxnId>,
) -> bool {
    let creator_visible = snapshot.txn_visible(version.created_txn, committed_set);
    if !creator_visible {
        return false;
    }
    match version.deleted_txn {
        None => true,
        Some(del_txn) => !snapshot.txn_visible(del_txn, committed_set),
    }
}

#[derive(Default)]
struct VersionStoreInner {
    /// Version chains keyed by `(table, page_id, slot_id)`, ordered oldest -> newest.
    chains: HashMap<RowKey, Vec<RowVersion>>,
    committed: HashSet<TxnId>,
    aborted: HashSet<TxnId>,
}

/// MVCC row version store backing `IsolationLevel::Snapshot` and `IsolationLevel::ReadCommittedSnapshot`,
/// with SQL Server error 3960 write-write conflict detection and safe garbage collection.
pub struct VersionStore {
    inner: RwLock<VersionStoreInner>,
}

impl VersionStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(VersionStoreInner::default()),
        }
    }

    /// Inserts a new row version created by `txn_id`.
    pub fn insert_version(&self, key: RowKey, txn_id: TxnId, row_bytes: Vec<u8>) {
        let mut guard = self.inner.write().unwrap();
        guard.chains.entry(key).or_default().push(RowVersion {
            created_txn: txn_id,
            deleted_txn: None,
            row_bytes,
        });
    }

    /// Updates a row version for `txn_id`, returning the previous version's bytes if one existed.
    /// When `snapshot` is `Some(snap)` (i.e. `IsolationLevel::Snapshot`), checks for concurrent
    /// write-write update conflicts and returns SQL Server error 3960 if another non-aborted
    /// transaction modified or deleted this row since `snap` began.
    pub fn update_version(
        &self,
        key: RowKey,
        txn_id: TxnId,
        new_row_bytes: Vec<u8>,
        snapshot: Option<&Snapshot>,
    ) -> CasResult<Option<Vec<u8>>> {
        let mut guard = self.inner.write().unwrap();

        if let Some(snap) = snapshot {
            check_snapshot_write_conflict(&guard, &key, txn_id, snap)?;
        }

        let old_bytes = mark_latest_deleted(&mut guard, &key, txn_id, snapshot);
        guard.chains.entry(key).or_default().push(RowVersion {
            created_txn: txn_id,
            deleted_txn: None,
            row_bytes: new_row_bytes,
        });
        Ok(old_bytes)
    }

    /// Marks the visible version of `key` as deleted by `txn_id`, returning the deleted bytes.
    /// Under `IsolationLevel::Snapshot` (`snapshot = Some(snap)`), raises SQL Server error 3960
    /// on concurrent write-write conflict.
    pub fn delete_version(
        &self,
        key: RowKey,
        txn_id: TxnId,
        snapshot: Option<&Snapshot>,
    ) -> CasResult<Option<Vec<u8>>> {
        let mut guard = self.inner.write().unwrap();

        if let Some(snap) = snapshot {
            check_snapshot_write_conflict(&guard, &key, txn_id, snap)?;
        }

        Ok(mark_latest_deleted(&mut guard, &key, txn_id, snapshot))
    }

    /// Reads the row version visible to `snapshot` (for `Snapshot` and `ReadCommittedSnapshot`).
    pub fn read_visible(&self, key: &RowKey, snapshot: &Snapshot) -> Option<Vec<u8>> {
        let guard = self.inner.read().unwrap();
        let chain = guard.chains.get(key)?;
        for ver in chain.iter().rev() {
            if is_visible_for_snapshot(ver, snapshot, &guard.committed) {
                return Some(ver.row_bytes.clone());
            }
        }
        None
    }

    /// Reads the latest non-aborted version even if uncommitted (for `ReadUncommitted` / NOLOCK).
    pub fn read_latest_uncommitted(&self, key: &RowKey) -> Option<Vec<u8>> {
        let guard = self.inner.read().unwrap();
        let chain = guard.chains.get(key)?;
        for ver in chain.iter().rev() {
            if guard.aborted.contains(&ver.created_txn) {
                continue;
            }
            if let Some(del) = ver.deleted_txn {
                if !guard.aborted.contains(&del) {
                    return None;
                }
            }
            return Some(ver.row_bytes.clone());
        }
        None
    }

    /// Reads the latest version that is either committed or created by `txn_id` itself
    /// (for lock-protected `ReadCommitted`, `RepeatableRead`, `Serializable`).
    pub fn read_latest_committed_or_own(&self, key: &RowKey, txn_id: TxnId) -> Option<Vec<u8>> {
        let guard = self.inner.read().unwrap();
        let chain = guard.chains.get(key)?;
        for ver in chain.iter().rev() {
            let created_ok = ver.created_txn == txn_id
                || ver.created_txn.0 == 0
                || guard.committed.contains(&ver.created_txn);
            if !created_ok {
                continue;
            }
            let deleted_visible = match ver.deleted_txn {
                None => false,
                Some(del) => del == txn_id || guard.committed.contains(&del),
            };
            if !deleted_visible {
                return Some(ver.row_bytes.clone());
            }
        }
        None
    }

    /// Scans all rows in `table` visible to `snapshot`.
    pub fn scan_table_visible(&self, table: &str, snapshot: &Snapshot) -> Vec<(RowKey, Vec<u8>)> {
        let guard = self.inner.read().unwrap();
        let mut out = Vec::new();
        for (key, chain) in &guard.chains {
            if key.table != table {
                continue;
            }
            for ver in chain.iter().rev() {
                if is_visible_for_snapshot(ver, snapshot, &guard.committed) {
                    out.push((key.clone(), ver.row_bytes.clone()));
                    break;
                }
            }
        }
        out.sort_by_key(|(k, _)| (k.page_id, k.slot_id));
        out
    }

    /// Scans all rows in `table` using `ReadUncommitted` semantics.
    pub fn scan_table_uncommitted(&self, table: &str) -> Vec<(RowKey, Vec<u8>)> {
        let guard = self.inner.read().unwrap();
        let mut out = Vec::new();
        for (key, chain) in &guard.chains {
            if key.table != table {
                continue;
            }
            for ver in chain.iter().rev() {
                if guard.aborted.contains(&ver.created_txn) {
                    continue;
                }
                if let Some(del) = ver.deleted_txn {
                    if !guard.aborted.contains(&del) {
                        break;
                    }
                }
                out.push((key.clone(), ver.row_bytes.clone()));
                break;
            }
        }
        out.sort_by_key(|(k, _)| (k.page_id, k.slot_id));
        out
    }

    /// Scans all rows in `table` visible to committed/own state (for locking isolation levels).
    pub fn scan_table_committed_or_own(&self, table: &str, txn_id: TxnId) -> Vec<(RowKey, Vec<u8>)> {
        let guard = self.inner.read().unwrap();
        let mut out = Vec::new();
        for (key, chain) in &guard.chains {
            if key.table != table {
                continue;
            }
            for ver in chain.iter().rev() {
                let created_ok = ver.created_txn == txn_id
                    || ver.created_txn.0 == 0
                    || guard.committed.contains(&ver.created_txn);
                if !created_ok {
                    continue;
                }
                let deleted_visible = match ver.deleted_txn {
                    None => false,
                    Some(del) => del == txn_id || guard.committed.contains(&del),
                };
                if !deleted_visible {
                    out.push((key.clone(), ver.row_bytes.clone()));
                    break;
                }
            }
        }
        out.sort_by_key(|(k, _)| (k.page_id, k.slot_id));
        out
    }

    /// Marks `txn_id` as committed so its row versions become visible to eligible snapshots.
    pub fn mark_committed(&self, txn_id: TxnId) {
        let mut guard = self.inner.write().unwrap();
        guard.committed.insert(txn_id);
    }

    /// Marks `txn_id` as aborted and immediately cleans up its uncommitted row versions
    /// and un-marks any rows it had tentatively deleted.
    pub fn mark_aborted(&self, txn_id: TxnId) {
        let mut guard = self.inner.write().unwrap();
        guard.aborted.insert(txn_id);
        guard.chains.retain(|_, chain| {
            chain.retain(|v| v.created_txn != txn_id);
            for v in chain.iter_mut() {
                if v.deleted_txn == Some(txn_id) {
                    v.deleted_txn = None;
                }
            }
            !chain.is_empty()
        });
    }

    /// Reverts the most recent uncommitted insert by `txn_id` on `key` (used by savepoint rollback).
    pub fn revert_insert(&self, key: &RowKey, txn_id: TxnId) {
        let mut guard = self.inner.write().unwrap();
        if let Some(chain) = guard.chains.get_mut(key) {
            if let Some(pos) = chain.iter().rposition(|v| v.created_txn == txn_id) {
                chain.remove(pos);
            }
            if chain.is_empty() {
                guard.chains.remove(key);
            }
        }
    }

    /// Reverts the most recent uncommitted update by `txn_id` on `key` (used by savepoint rollback).
    pub fn revert_update(&self, key: &RowKey, txn_id: TxnId) {
        let mut guard = self.inner.write().unwrap();
        if let Some(chain) = guard.chains.get_mut(key) {
            if let Some(pos) = chain.iter().rposition(|v| v.created_txn == txn_id) {
                chain.remove(pos);
            }
            if let Some(prev) = chain.iter_mut().rev().find(|v| v.deleted_txn == Some(txn_id)) {
                prev.deleted_txn = None;
            }
            if chain.is_empty() {
                guard.chains.remove(key);
            }
        }
    }

    /// Reverts the most recent uncommitted delete by `txn_id` on `key` (used by savepoint rollback).
    pub fn revert_delete(&self, key: &RowKey, txn_id: TxnId) {
        let mut guard = self.inner.write().unwrap();
        if let Some(chain) = guard.chains.get_mut(key) {
            if let Some(prev) = chain.iter_mut().rev().find(|v| v.deleted_txn == Some(txn_id)) {
                prev.deleted_txn = None;
            }
        }
    }

    /// Garbage collects obsolete row versions that are strictly older than `oldest_active_snapshot`
    /// (or all committed-deleted versions if `oldest_active_snapshot` is `None`), plus any
    /// versions created by aborted transactions. Returns the number of versions reclaimed.
    pub fn gc(&self, oldest_active_snapshot: Option<TxnId>) -> usize {
        let mut guard = self.inner.write().unwrap();
        let VersionStoreInner {
            chains,
            committed,
            aborted,
        } = &mut *guard;
        let mut removed = 0usize;

        let mut empty_keys = Vec::new();
        for (key, chain) in chains.iter_mut() {
            let before = chain.len();
            for v in chain.iter_mut() {
                if let Some(d) = v.deleted_txn {
                    if aborted.contains(&d) {
                        v.deleted_txn = None;
                    }
                }
            }
            chain.retain(|v| {
                if aborted.contains(&v.created_txn) {
                    return false;
                }
                if let Some(del) = v.deleted_txn {
                    if committed.contains(&del) {
                        match oldest_active_snapshot {
                            None => return false,
                            Some(horizon) if del.0 < horizon.0 => return false,
                            _ => {}
                        }
                    }
                }
                true
            });
            removed += before - chain.len();
            if chain.is_empty() {
                empty_keys.push(key.clone());
            }
        }
        for key in empty_keys {
            chains.remove(&key);
        }
        removed
    }

    /// Total number of stored versions across all row keys.
    pub fn version_count(&self) -> usize {
        self.inner
            .read()
            .unwrap()
            .chains
            .values()
            .map(Vec::len)
            .sum()
    }

    /// Number of versions stored for a specific row key.
    pub fn chain_len(&self, key: &RowKey) -> usize {
        self.inner
            .read()
            .unwrap()
            .chains
            .get(key)
            .map(Vec::len)
            .unwrap_or(0)
    }

    /// Returns a clone of the committed transaction set.
    pub fn committed_txns(&self) -> HashSet<TxnId> {
        self.inner.read().unwrap().committed.clone()
    }
}

impl Default for VersionStore {
    fn default() -> Self {
        Self::new()
    }
}

fn check_snapshot_write_conflict(
    inner: &VersionStoreInner,
    key: &RowKey,
    txn_id: TxnId,
    snapshot: &Snapshot,
) -> CasResult<()> {
    let Some(chain) = inner.chains.get(key) else {
        return Ok(());
    };

    for ver in chain {
        if ver.created_txn != txn_id
            && ver.created_txn.0 != 0
            && !inner.aborted.contains(&ver.created_txn)
            && snapshot.is_concurrent_or_later(ver.created_txn)
        {
            return Err(snapshot_conflict_error(&key.table));
        }
        if let Some(del) = ver.deleted_txn {
            if del != txn_id
                && !inner.aborted.contains(&del)
                && snapshot.is_concurrent_or_later(del)
            {
                return Err(snapshot_conflict_error(&key.table));
            }
        }
    }
    Ok(())
}

fn mark_latest_deleted(
    inner: &mut VersionStoreInner,
    key: &RowKey,
    txn_id: TxnId,
    snapshot: Option<&Snapshot>,
) -> Option<Vec<u8>> {
    let committed = &inner.committed;
    let chain = inner.chains.get_mut(key)?;

    for ver in chain.iter_mut().rev() {
        let target = match snapshot {
            Some(snap) => is_visible_for_snapshot(ver, snap, committed),
            None => {
                let created_ok = ver.created_txn == txn_id
                    || ver.created_txn.0 == 0
                    || committed.contains(&ver.created_txn);
                let not_deleted = match ver.deleted_txn {
                    None => true,
                    Some(del) => inner.aborted.contains(&del),
                };
                created_ok && not_deleted
            }
        };
        if target {
            ver.deleted_txn = Some(txn_id);
            return Some(ver.row_bytes.clone());
        }
    }
    None
}

fn snapshot_conflict_error(table: &str) -> CasError {
    CasError::Sql {
        number: 3960,
        message: format!(
            "Snapshot isolation transaction aborted due to update conflict. You cannot use snapshot isolation to access table '{}' directly or indirectly to update, delete, or modify the row that has been modified or deleted by another transaction. Retry the transaction.",
            table
        ),
    }
}
