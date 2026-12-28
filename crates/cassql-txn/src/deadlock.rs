use cassql_core::TxnId;
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// Standard SQL Server deadlock priority levels (`SET DEADLOCK_PRIORITY`).
pub const DEADLOCK_PRIORITY_LOW: i8 = -5;
pub const DEADLOCK_PRIORITY_NORMAL: i8 = 0;
pub const DEADLOCK_PRIORITY_HIGH: i8 = 5;

/// Per-transaction metadata used for SQL Server deadlock victim selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxnDeadlockInfo {
    /// SQL Server `SET DEADLOCK_PRIORITY` (-10..=10, default 0). Lower is chosen as victim first.
    pub priority: i8,
    /// Approximate undo/log work performed. Fewer log records = cheaper rollback = chosen first.
    pub log_records: u64,
    /// Transaction identifier; higher value is younger and chosen first on tie.
    pub txn_id: TxnId,
}

impl TxnDeadlockInfo {
    pub fn default_for(txn_id: TxnId) -> Self {
        Self {
            priority: DEADLOCK_PRIORITY_NORMAL,
            log_records: 0,
            txn_id,
        }
    }

    /// Returns a comparable victim selection key: smaller key is chosen as victim first.
    /// 1. Lowest deadlock priority
    /// 2. Fewest log records (least rollback work)
    /// 3. Youngest transaction (highest TxnId)
    pub fn victim_rank(&self) -> (i8, u64, std::cmp::Reverse<u64>) {
        (self.priority, self.log_records, std::cmp::Reverse(self.txn_id.0))
    }
}

/// Report emitted when the deadlock detector breaks a cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadlockReport {
    pub victim: TxnId,
    pub cycle: Vec<TxnId>,
    pub resource: String,
    pub detected_at_ms: u64,
}

/// Directed wait-for graph: an edge `waiter -> holder` means `waiter` is blocked waiting
/// for a lock currently held by `holder` on `resource`.
#[derive(Debug, Default, Clone)]
pub struct WaitForGraph {
    /// Maps waiter -> (holder -> resource description).
    edges: HashMap<TxnId, HashMap<TxnId, String>>,
}

impl WaitForGraph {
    pub fn new() -> Self {
        Self {
            edges: HashMap::new(),
        }
    }

    /// Adds a wait edge `waiter -> holder` for `resource`. Self-edges are ignored.
    pub fn add_wait(&mut self, waiter: TxnId, holder: TxnId, resource: impl Into<String>) {
        if waiter == holder {
            return;
        }
        self.edges
            .entry(waiter)
            .or_default()
            .insert(holder, resource.into());
    }

    /// Replaces all outgoing wait edges for `waiter` with edges to `holders` for `resource`.
    pub fn set_waits(
        &mut self,
        waiter: TxnId,
        holders: impl IntoIterator<Item = TxnId>,
        resource: impl Into<String>,
    ) {
        let res = resource.into();
        let entry = self.edges.entry(waiter).or_default();
        entry.clear();
        for holder in holders {
            if holder != waiter {
                entry.insert(holder, res.clone());
            }
        }
        if entry.is_empty() {
            self.edges.remove(&waiter);
        }
    }

    /// Removes all outgoing wait edges for `waiter` (e.g. when granted, timed out, or aborted).
    pub fn remove_waiter(&mut self, waiter: TxnId) {
        self.edges.remove(&waiter);
    }

    /// Removes a specific wait edge `waiter -> holder`.
    pub fn remove_edge(&mut self, waiter: TxnId, holder: TxnId) {
        if let Some(targets) = self.edges.get_mut(&waiter) {
            targets.remove(&holder);
            if targets.is_empty() {
                self.edges.remove(&waiter);
            }
        }
    }

    /// Removes a transaction completely (both outgoing and incoming wait edges).
    pub fn remove_txn(&mut self, txn: TxnId) {
        self.edges.remove(&txn);
        self.edges.retain(|_, targets| {
            targets.remove(&txn);
            !targets.is_empty()
        });
    }

    /// Returns all currently tracked edges `(waiter, holder, resource)`.
    pub fn edges(&self) -> Vec<(TxnId, TxnId, String)> {
        let mut out = Vec::new();
        for (&waiter, targets) in &self.edges {
            for (&holder, res) in targets {
                out.push((waiter, holder, res.clone()));
            }
        }
        out.sort_by_key(|(w, h, _)| (w.0, h.0));
        out
    }

    /// Detects a directed cycle reachable from `start`.
    /// Returns `(cycle_nodes, closing_resource)` where `cycle_nodes` is ordered along the wait chain.
    pub fn find_cycle_from(&self, start: TxnId) -> Option<(Vec<TxnId>, String)> {
        self.find_cycle_from_owner(start, &|txn| txn)
    }

    fn find_cycle_from_owner(&self, start: TxnId, owner: &impl Fn(TxnId) -> TxnId) -> Option<(Vec<TxnId>, String)> {
        let mut path: Vec<TxnId> = Vec::new();
        let mut on_stack: HashMap<TxnId, usize> = HashMap::new();
        let mut visited: HashSet<TxnId> = HashSet::new();
        self.dfs(start, &mut path, &mut on_stack, &mut visited, owner)
    }

    /// Detects any directed cycle anywhere in the wait-for graph.
    pub fn detect_any_cycle(&self) -> Option<(Vec<TxnId>, String)> {
        self.detect_any_cycle_with_owner(&|txn| txn)
    }

    fn detect_any_cycle_with_owner(&self, owner: &impl Fn(TxnId) -> TxnId) -> Option<(Vec<TxnId>, String)> {
        let mut visited: HashSet<TxnId> = HashSet::new();
        let mut nodes: Vec<TxnId> = self.edges.keys().copied().collect();
        nodes.sort_by_key(|t| t.0);
        for start in nodes {
            if visited.contains(&start) {
                continue;
            }
            let mut path = Vec::new();
            let mut on_stack = HashMap::new();
            if let Some(found) = self.dfs(start, &mut path, &mut on_stack, &mut visited, owner) {
                return Some(found);
            }
        }
        None
    }

    fn dfs(
        &self,
        node: TxnId,
        path: &mut Vec<TxnId>,
        on_stack: &mut HashMap<TxnId, usize>,
        visited: &mut HashSet<TxnId>,
        owner: &impl Fn(TxnId) -> TxnId,
    ) -> Option<(Vec<TxnId>, String)> {
        let idx = path.len();
        path.push(node);
        on_stack.insert(node, idx);

        if let Some(neighbors) = self.edges.get(&node) {
            // Sort neighbors by TxnId for deterministic cycle discovery.
            let mut ordered: Vec<(TxnId, &String)> =
                neighbors.iter().map(|(&h, r)| (h, r)).collect();
            ordered.sort_by_key(|(h, _)| h.0);

            for (next, res) in ordered {
                let next = owner(next);
                if let Some(&cycle_start) = on_stack.get(&next) {
                    let cycle = path[cycle_start..].to_vec();
                    return Some((cycle, res.clone()));
                }
                if !visited.contains(&next) {
                    if let Some(found) = self.dfs(next, path, on_stack, visited, owner) {
                        return Some(found);
                    }
                }
            }
        }

        path.pop();
        on_stack.remove(&node);
        visited.insert(node);
        None
    }
}

/// Deadlock detector combining `WaitForGraph` with SQL Server victim selection rules.
#[derive(Debug, Default)]
pub struct DeadlockDetector {
    graph: WaitForGraph,
    txn_info: HashMap<TxnId, TxnDeadlockInfo>,
    owners: HashMap<TxnId, u16>,
    session_waiters: HashMap<u16, TxnId>,
    reports: Vec<DeadlockReport>,
}

impl DeadlockDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_txn(&mut self, txn_id: TxnId, priority: i8) {
        let clamped = priority.clamp(-10, 10);
        self.txn_info
            .entry(txn_id)
            .and_modify(|info| info.priority = clamped)
            .or_insert(TxnDeadlockInfo {
                priority: clamped,
                log_records: 0,
                txn_id,
            });
    }

    pub fn set_priority(&mut self, txn_id: TxnId, priority: i8) {
        self.register_txn(txn_id, priority);
    }

    pub fn register_session(&mut self, txn_id: TxnId, spid: u16) {
        if spid != 0 {
            self.owners.insert(txn_id, spid);
        }
    }

    pub fn record_log_work(&mut self, txn_id: TxnId, delta: u64) {
        let entry = self
            .txn_info
            .entry(txn_id)
            .or_insert_with(|| TxnDeadlockInfo::default_for(txn_id));
        entry.log_records = entry.log_records.saturating_add(delta);
    }

    pub fn unregister_txn(&mut self, txn_id: TxnId) {
        self.remove_edges(txn_id);
        self.txn_info.remove(&txn_id);
        self.owners.remove(&txn_id);
    }

    pub fn add_wait(&mut self, waiter: TxnId, holders: &[TxnId], resource: impl Into<String>) {
        if let Some(&spid) = self.owners.get(&waiter) {
            self.session_waiters.insert(spid, waiter);
        }
        self.graph
            .set_waits(waiter, holders.iter().copied(), resource);
    }

    pub fn remove_waiter(&mut self, waiter: TxnId) {
        if let Some(spid) = self.owners.get(&waiter) {
            if self.session_waiters.get(spid) == Some(&waiter) {
                self.session_waiters.remove(spid);
            }
        }
        self.graph.remove_waiter(waiter);
    }

    /// Removes the edges from and to `txn_id`, which stays registered.
    pub fn remove_edges(&mut self, txn_id: TxnId) {
        self.remove_waiter(txn_id);
        self.graph.remove_txn(txn_id);
    }

    pub fn graph(&self) -> &WaitForGraph {
        &self.graph
    }

    pub fn reports(&self) -> &[DeadlockReport] {
        &self.reports
    }

    /// Selects the SQL Server deadlock victim from a cycle:
    /// lowest priority -> fewest log records -> youngest txn (highest TxnId).
    pub fn select_victim(&self, cycle: &[TxnId]) -> TxnId {
        cycle
            .iter()
            .copied()
            .min_by_key(|&txn_id| {
                self.txn_info
                    .get(&txn_id)
                    .copied()
                    .unwrap_or_else(|| TxnDeadlockInfo::default_for(txn_id))
                    .victim_rank()
            })
            .expect("deadlock cycle must be non-empty")
    }

    /// Checks for a deadlock cycle involving `waiter`. If detected, chooses the victim,
    /// records a `DeadlockReport`, and returns it.
    pub fn detect_for(&mut self, waiter: TxnId) -> Option<DeadlockReport> {
        let (cycle, resource) = self.graph.find_cycle_from_owner(waiter, &|holder| self.waiting_owner(holder))?;
        Some(self.build_and_record_report(cycle, resource))
    }

    /// Scans the entire wait-for graph for any deadlock cycle.
    pub fn detect(&mut self) -> Option<DeadlockReport> {
        let (cycle, resource) = self.graph.detect_any_cycle_with_owner(&|holder| self.waiting_owner(holder))?;
        Some(self.build_and_record_report(cycle, resource))
    }

    /// A sessão executa um comando por vez. Siga o dono que espera, mesmo quando outro dono da sessão tem a trava.
    fn waiting_owner(&self, holder: TxnId) -> TxnId {
        self.owners.get(&holder).and_then(|spid| self.session_waiters.get(spid)).copied().unwrap_or(holder)
    }

    fn build_and_record_report(&mut self, cycle: Vec<TxnId>, resource: String) -> DeadlockReport {
        let victim = self.select_victim(&cycle);
        let detected_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let report = DeadlockReport {
            victim,
            cycle,
            resource,
            detected_at_ms,
        };
        self.reports.push(report.clone());
        report
    }
}
