use crate::deadlock::{DeadlockDetector, DeadlockReport};
use cassql_core::{CasError, CasResult, TxnId};
use std::collections::{HashMap, VecDeque};
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

const NUM_SHARDS: usize = 64;

/// SQL Server default lock escalation threshold per table/HoBT.
pub const DEFAULT_ESCALATION_THRESHOLD: usize = 5000;

/// Granular lockable resources modeled after SQL Server lock hierarchy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LockResource {
    Database(String),
    Table(String),
    Page(String, u64),
    Row(String, u64, u16),
    /// Valor de uma chave (PRIMARY KEY, UNIQUE ou referenciada por FK), pelo hash das colunas e dos valores. Dois valores
    /// com o mesmo hash só esperam um pelo outro.
    Key(String, u64),
    KeyRange(String, String, String),
    AppLock(String),
    /// Nome de objeto (`banco.schema.nome`) em uso por um DDL, exista o objeto ou não.
    Object(String),
    ConversationGroup(String, [u8; 16]),
    ConversationRoute(String, [u8; 16]),
}

impl LockResource {
    /// Returns the `sys.dm_tran_locks` resource_type string.
    pub fn resource_type(&self) -> &'static str {
        match self {
            LockResource::Database(_) => "DATABASE",
            LockResource::Table(_) | LockResource::Object(_) => "OBJECT",
            LockResource::Page(_, _) => "PAGE",
            LockResource::Row(_, _, _) => "RID",
            LockResource::Key(_, _) | LockResource::KeyRange(_, _, _) => "KEY",
            LockResource::AppLock(_) => "APPLICATION",
            LockResource::ConversationGroup(..) => "CONVERSATION_GROUP",
            LockResource::ConversationRoute(..) => "CONVERSATION_ENDPOINT",
        }
    }

    /// Returns the associated table name if this resource is table/page/row/key-range scoped.
    pub fn table_name(&self) -> Option<&str> {
        match self {
            LockResource::Table(t)
            | LockResource::Page(t, _)
            | LockResource::Row(t, _, _)
            | LockResource::Key(t, _)
            | LockResource::KeyRange(t, _, _) => Some(t.as_str()),
            LockResource::Database(_) | LockResource::AppLock(_) | LockResource::Object(_)
            | LockResource::ConversationGroup(..) | LockResource::ConversationRoute(..) => None,
        }
    }

    fn is_fine_grained(&self) -> bool {
        matches!(self, LockResource::Row(_, _, _) | LockResource::Page(_, _) | LockResource::Key(_, _))
    }

    /// Chaves são liberadas na escalação, mas não a provocam: o limiar segue contando só linhas e páginas.
    fn counts_for_escalation(&self) -> bool {
        self.is_fine_grained() && !matches!(self, LockResource::Key(_, _))
    }
}

impl fmt::Display for LockResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockResource::Database(db) => write!(f, "DATABASE:{}", db),
            LockResource::Table(t) | LockResource::Object(t) => write!(f, "OBJECT:{}", t),
            LockResource::Page(t, p) => write!(f, "PAGE:{}:{}", t, p),
            LockResource::Row(t, p, s) => write!(f, "RID:{}:{}:{}", t, p, s),
            LockResource::Key(t, hash) => write!(f, "KEY:{}:({:016x})", t, hash),
            LockResource::KeyRange(t, lo, hi) => write!(f, "KEY:{}:[{}..{}]", t, lo, hi),
            LockResource::AppLock(name) => write!(f, "APPLICATION:{}", name),
            LockResource::ConversationGroup(db, group) => write!(f, "CONVERSATION_GROUP:{db}:{group:02x?}"),
            LockResource::ConversationRoute(db, handle) => write!(f, "CONVERSATION_ENDPOINT:{db}:{handle:02x?}"),
        }
    }
}

/// Complete SQL Server lock modes including intent, schema, and key-range modes.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockMode {
    Shared,
    Update,
    Exclusive,
    IntentShared,
    IntentExclusive,
    SharedIntentExclusive,
    SchemaStability,
    SchemaModification,
    RangeS_S,
    RangeS_U,
    RangeI_N,
    RangeX_X,
}

impl LockMode {
    pub const ALL: [LockMode; 12] = [
        LockMode::Shared,
        LockMode::Update,
        LockMode::Exclusive,
        LockMode::IntentShared,
        LockMode::IntentExclusive,
        LockMode::SharedIntentExclusive,
        LockMode::SchemaStability,
        LockMode::SchemaModification,
        LockMode::RangeS_S,
        LockMode::RangeS_U,
        LockMode::RangeI_N,
        LockMode::RangeX_X,
    ];

    /// Short SQL Server request_mode label used in `sys.dm_tran_locks`.
    pub fn short_name(self) -> &'static str {
        match self {
            LockMode::Shared => "S",
            LockMode::Update => "U",
            LockMode::Exclusive => "X",
            LockMode::IntentShared => "IS",
            LockMode::IntentExclusive => "IX",
            LockMode::SharedIntentExclusive => "SIX",
            LockMode::SchemaStability => "Sch-S",
            LockMode::SchemaModification => "Sch-M",
            LockMode::RangeS_S => "RangeS-S",
            LockMode::RangeS_U => "RangeS-U",
            LockMode::RangeI_N => "RangeI-N",
            LockMode::RangeX_X => "RangeX-X",
        }
    }

    /// Exact SQL Server lock compatibility matrix.
    /// Returns `true` if `self` (existing/granted) and `other` (requested) can be held
    /// concurrently by different transactions without conflict.
    pub fn is_compatible(self, other: LockMode) -> bool {
        use LockMode::*;
        // Sch-M conflicts with every lock mode (including Sch-S and Sch-M).
        if matches!(self, SchemaModification) || matches!(other, SchemaModification) {
            return false;
        }
        // Sch-S is compatible with every lock mode except Sch-M.
        if matches!(self, SchemaStability) || matches!(other, SchemaStability) {
            return true;
        }

        match (self, other) {
            // IntentShared (IS)
            (IntentShared, IntentShared)
            | (IntentShared, Shared)
            | (IntentShared, Update)
            | (IntentShared, IntentExclusive)
            | (IntentShared, SharedIntentExclusive)
            | (IntentShared, RangeS_S)
            | (IntentShared, RangeS_U)
            | (IntentShared, RangeI_N) => true,
            (IntentShared, Exclusive) | (IntentShared, RangeX_X) => false,

            // Shared (S)
            (Shared, IntentShared)
            | (Shared, Shared)
            | (Shared, Update)
            | (Shared, RangeS_S)
            | (Shared, RangeS_U)
            | (Shared, RangeI_N) => true,
            (Shared, IntentExclusive)
            | (Shared, SharedIntentExclusive)
            | (Shared, Exclusive)
            | (Shared, RangeX_X) => false,

            // Update (U)
            (Update, IntentShared)
            | (Update, Shared)
            | (Update, RangeS_S)
            | (Update, RangeI_N) => true,
            (Update, Update)
            | (Update, IntentExclusive)
            | (Update, SharedIntentExclusive)
            | (Update, Exclusive)
            | (Update, RangeS_U)
            | (Update, RangeX_X) => false,

            // IntentExclusive (IX)
            (IntentExclusive, IntentShared)
            | (IntentExclusive, IntentExclusive)
            | (IntentExclusive, RangeI_N) => true,
            (IntentExclusive, Shared)
            | (IntentExclusive, Update)
            | (IntentExclusive, SharedIntentExclusive)
            | (IntentExclusive, Exclusive)
            | (IntentExclusive, RangeS_S)
            | (IntentExclusive, RangeS_U)
            | (IntentExclusive, RangeX_X) => false,

            // SharedIntentExclusive (SIX)
            (SharedIntentExclusive, IntentShared) | (SharedIntentExclusive, RangeI_N) => true,
            (SharedIntentExclusive, Shared)
            | (SharedIntentExclusive, Update)
            | (SharedIntentExclusive, IntentExclusive)
            | (SharedIntentExclusive, SharedIntentExclusive)
            | (SharedIntentExclusive, Exclusive)
            | (SharedIntentExclusive, RangeS_S)
            | (SharedIntentExclusive, RangeS_U)
            | (SharedIntentExclusive, RangeX_X) => false,

            // Exclusive (X)
            (Exclusive, RangeI_N) => true,
            (Exclusive, _) => false,

            // RangeS-S
            (RangeS_S, IntentShared)
            | (RangeS_S, Shared)
            | (RangeS_S, Update)
            | (RangeS_S, RangeS_S)
            | (RangeS_S, RangeS_U) => true,
            (RangeS_S, IntentExclusive)
            | (RangeS_S, SharedIntentExclusive)
            | (RangeS_S, Exclusive)
            | (RangeS_S, RangeI_N)
            | (RangeS_S, RangeX_X) => false,

            // RangeS-U
            (RangeS_U, IntentShared) | (RangeS_U, Shared) | (RangeS_U, RangeS_S) => true,
            (RangeS_U, Update)
            | (RangeS_U, IntentExclusive)
            | (RangeS_U, SharedIntentExclusive)
            | (RangeS_U, Exclusive)
            | (RangeS_U, RangeS_U)
            | (RangeS_U, RangeI_N)
            | (RangeS_U, RangeX_X) => false,

            // RangeI-N (Insert range intent + Null resource lock)
            (RangeI_N, IntentShared)
            | (RangeI_N, Shared)
            | (RangeI_N, Update)
            | (RangeI_N, IntentExclusive)
            | (RangeI_N, SharedIntentExclusive)
            | (RangeI_N, Exclusive)
            | (RangeI_N, RangeI_N) => true,
            (RangeI_N, RangeS_S) | (RangeI_N, RangeS_U) | (RangeI_N, RangeX_X) => false,

            // RangeX-X (Exclusive range + Exclusive resource; only Sch-S handled above is compatible)
            (RangeX_X, _) => false,

            // Already handled above
            (SchemaStability, _)
            | (_, SchemaStability)
            | (SchemaModification, _)
            | (_, SchemaModification) => unreachable!(),
        }
    }

    /// Returns `true` if holding `self` already grants all restrictions required by `other`
    /// (so acquiring `other` on the same resource by the same transaction needs no upgrade).
    pub fn subsumes(self, other: LockMode) -> bool {
        if self == other {
            return true;
        }
        // `self` subsumes `other` iff every mode compatible with `self` is also compatible with `other`.
        // This guarantees mathematical soundness of re-entrancy and lock conversion.
        LockMode::ALL
            .iter()
            .all(|&m| !self.is_compatible(m) || other.is_compatible(m))
    }

    /// Returns the least-restrictive lock mode that subsumes both `self` and `other`
    /// when a single transaction upgrades or combines locks on the same resource.
    pub fn combine(self, other: LockMode) -> LockMode {
        if self.subsumes(other) {
            return self;
        }
        if other.subsumes(self) {
            return other;
        }
        use LockMode::*;
        match (self, other) {
            (Shared, IntentExclusive) | (IntentExclusive, Shared) => SharedIntentExclusive,
            (Update, IntentExclusive)
            | (IntentExclusive, Update)
            | (Update, SharedIntentExclusive)
            | (SharedIntentExclusive, Update) => Exclusive,
            (RangeS_S, Update) | (Update, RangeS_S) => RangeS_U,
            (RangeS_S, IntentExclusive)
            | (IntentExclusive, RangeS_S)
            | (RangeS_S, SharedIntentExclusive)
            | (SharedIntentExclusive, RangeS_S)
            | (RangeS_S, Exclusive)
            | (Exclusive, RangeS_S)
            | (RangeS_S, RangeI_N)
            | (RangeI_N, RangeS_S)
            | (RangeS_U, IntentExclusive)
            | (IntentExclusive, RangeS_U)
            | (RangeS_U, SharedIntentExclusive)
            | (SharedIntentExclusive, RangeS_U)
            | (RangeS_U, Exclusive)
            | (Exclusive, RangeS_U)
            | (RangeS_U, RangeI_N)
            | (RangeI_N, RangeS_U)
            | (RangeI_N, Exclusive)
            | (Exclusive, RangeI_N) => RangeX_X,
            _ => {
                // Pick the least-restrictive mode in ALL that subsumes both `self` and `other`.
                let candidates = [
                    Shared,
                    Update,
                    IntentExclusive,
                    SharedIntentExclusive,
                    Exclusive,
                    RangeS_S,
                    RangeS_U,
                    RangeX_X,
                    SchemaModification,
                ];
                for cand in candidates {
                    if cand.subsumes(self) && cand.subsumes(other) {
                        return cand;
                    }
                }
                SchemaModification
            }
        }
    }

    /// Returns `true` if this mode represents a modification / exclusive intent (escalates to X).
    pub fn is_write_mode(self) -> bool {
        matches!(
            self,
            LockMode::Update
                | LockMode::Exclusive
                | LockMode::IntentExclusive
                | LockMode::SharedIntentExclusive
                | LockMode::SchemaModification
                | LockMode::RangeS_U
                | LockMode::RangeI_N
                | LockMode::RangeX_X
        )
    }
}

impl fmt::Display for LockMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_name())
    }
}

/// Returned when a lock request is granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockGrant {
    pub txn_id: TxnId,
    pub resource: LockResource,
    pub mode: LockMode,
    pub upgraded: bool,
    pub reentrant: bool,
    pub escalated: bool,
    pub waited: bool,
}

/// Lock status reported in `LockSnapshot` (`sys.dm_tran_locks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockStatus {
    Grant,
    Wait,
    Convert,
}

/// Diagnostic snapshot of an active or waiting lock (backs `sys.dm_tran_locks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockSnapshot {
    pub txn_id: TxnId,
    pub resource: LockResource,
    pub resource_type: String,
    pub resource_description: String,
    pub mode: LockMode,
    pub status: LockStatus,
    pub ref_count: u32,
}

#[derive(Debug, Clone, Copy)]
struct GrantedLock {
    mode: LockMode,
    ref_count: u32,
}

#[derive(Debug, Clone)]
struct WaitRequest {
    req_id: u64,
    txn_id: TxnId,
    mode: LockMode,
    is_upgrade: bool,
}

struct ResourceState {
    grants: HashMap<TxnId, GrantedLock>,
    wait_queue: VecDeque<WaitRequest>,
}

struct ResourceEntry {
    resource: LockResource,
    state: Mutex<ResourceState>,
    cvar: Condvar,
}

impl ResourceEntry {
    fn new(resource: LockResource) -> Self {
        Self {
            resource,
            state: Mutex::new(ResourceState {
                grants: HashMap::new(),
                wait_queue: VecDeque::new(),
            }),
            cvar: Condvar::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct RangeGrant {
    txn_id: TxnId,
    low: String,
    high: String,
    mode: LockMode,
    ref_count: u32,
}

#[derive(Debug, Clone)]
struct RangeWaitRequest {
    req_id: u64,
    txn_id: TxnId,
    low: String,
    high: String,
    mode: LockMode,
    is_upgrade: bool,
}

struct RangeTableState {
    grants: Vec<RangeGrant>,
    wait_queue: VecDeque<RangeWaitRequest>,
}

struct RangeTableEntry {
    table: String,
    state: Mutex<RangeTableState>,
    cvar: Condvar,
}

impl RangeTableEntry {
    fn new(table: String) -> Self {
        Self {
            table,
            state: Mutex::new(RangeTableState {
                grants: Vec::new(),
                wait_queue: VecDeque::new(),
            }),
            cvar: Condvar::new(),
        }
    }
}

fn ranges_overlap(a_low: &str, a_high: &str, b_low: &str, b_high: &str) -> bool {
    let a_lo_le_b_hi = a_low.is_empty() || b_high.is_empty() || a_low <= b_high;
    let b_lo_le_a_hi = b_low.is_empty() || a_high.is_empty() || b_low <= a_high;
    a_lo_le_b_hi && b_lo_le_a_hi
}

#[derive(Clone)]
enum WaitingTarget {
    Resource(Arc<ResourceEntry>),
    RangeTable(Arc<RangeTableEntry>),
}

impl WaitingTarget {
    fn notify_all(&self) {
        match self {
            WaitingTarget::Resource(e) => e.cvar.notify_all(),
            WaitingTarget::RangeTable(e) => e.cvar.notify_all(),
        }
    }
}

struct DeadlockState {
    detector: DeadlockDetector,
    victims: HashMap<TxnId, DeadlockReport>,
    waiting_on: HashMap<TxnId, WaitingTarget>,
}

impl DeadlockState {
    fn new() -> Self {
        Self {
            detector: DeadlockDetector::new(),
            victims: HashMap::new(),
            waiting_on: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct TxnHeldLocks {
    /// Held resource -> current lock mode.
    locks: HashMap<LockResource, LockMode>,
    /// Quantas delas contam para a escalação.
    escalatable: usize,
}

impl TxnHeldLocks {
    fn insert(&mut self, resource: LockResource, mode: LockMode) {
        let counts = resource.counts_for_escalation();
        if self.locks.insert(resource, mode).is_none() && counts {
            self.escalatable += 1;
        }
    }

    fn remove(&mut self, resource: &LockResource) {
        if self.locks.remove(resource).is_some() && resource.counts_for_escalation() {
            self.escalatable -= 1;
        }
    }
}

/// Granular, sharded SQL Server Lock Manager with lock upgrades, re-entrancy,
/// automatic lock escalation, Condvar timeouts (error 1222), and integrated
/// wait-for-graph deadlock detection (error 1205).
pub struct LockManager {
    /// Level 1: Sharded resource directory (short lock only to fetch/create `Arc<ResourceEntry>`).
    shards: Vec<RwLock<HashMap<LockResource, Arc<ResourceEntry>>>>,
    /// Level 1 (parallel): Per-table key-range lock directory for overlapping range conflict checks.
    range_tables: RwLock<HashMap<String, Arc<RangeTableEntry>>>,
    /// Level 2: Per-transaction held-lock registry.
    txn_table: RwLock<HashMap<TxnId, Arc<Mutex<TxnHeldLocks>>>>,
    /// Level 4: Wait-for graph & deadlock detector state (only locked on wait/deadlock/unregister).
    deadlock: Mutex<DeadlockState>,
    /// Automatic lock escalation threshold (fine-grained locks per table per txn). 0 disables.
    escalation_threshold: AtomicUsize,
    /// Monotonic wait-request ID generator.
    next_req_id: AtomicU64,
}

impl LockManager {
    pub fn new() -> Self {
        Self::with_escalation_threshold(DEFAULT_ESCALATION_THRESHOLD)
    }

    pub fn with_escalation_threshold(threshold: usize) -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(RwLock::new(HashMap::new()));
        }
        Self {
            shards,
            range_tables: RwLock::new(HashMap::new()),
            txn_table: RwLock::new(HashMap::new()),
            deadlock: Mutex::new(DeadlockState::new()),
            escalation_threshold: AtomicUsize::new(threshold),
            next_req_id: AtomicU64::new(1),
        }
    }

    pub fn set_escalation_threshold(&self, threshold: usize) {
        self.escalation_threshold.store(threshold, Ordering::SeqCst);
    }

    pub fn escalation_threshold(&self) -> usize {
        self.escalation_threshold.load(Ordering::SeqCst)
    }

    /// Registers a transaction with a SQL Server deadlock priority (-10..=10).
    pub fn register_txn(&self, txn_id: TxnId, deadlock_priority: i8) {
        let mut dl = self.deadlock.lock().unwrap();
        dl.detector.register_txn(txn_id, deadlock_priority);
    }

    /// Updates a transaction's deadlock priority (`SET DEADLOCK_PRIORITY`).
    pub fn set_deadlock_priority(&self, txn_id: TxnId, deadlock_priority: i8) {
        let mut dl = self.deadlock.lock().unwrap();
        dl.detector.set_priority(txn_id, deadlock_priority);
    }

    pub fn register_session(&self, txn_id: TxnId, spid: u16) {
        self.deadlock.lock().unwrap().detector.register_session(txn_id, spid);
    }

    /// Records undo/log work performed by a transaction (used as deadlock victim tie-breaker).
    pub fn record_log_work(&self, txn_id: TxnId, count: u64) {
        let mut dl = self.deadlock.lock().unwrap();
        dl.detector.record_log_work(txn_id, count);
    }

    /// Returns all deadlock reports recorded by the integrated deadlock detector.
    pub fn deadlock_reports(&self) -> Vec<DeadlockReport> {
        self.deadlock.lock().unwrap().detector.reports().to_vec()
    }

    /// Acquires a lock on `resource` in `mode` for `txn_id`, waiting up to `timeout_ms`.
    /// - Re-entrant acquisition by the same txn succeeds immediately.
    /// - Lock upgrade (e.g., S/U -> X) converts the existing lock when compatible or waits with upgrade priority.
    /// - Automatic lock escalation converts table row/page locks to a table S/X lock when threshold is exceeded.
    /// - Returns SQL Server error 1205 on deadlock and error 1222 on lock timeout.
    pub fn acquire(
        &self,
        txn_id: TxnId,
        resource: LockResource,
        mode: LockMode,
        timeout_ms: u64,
    ) -> CasResult<LockGrant> {
        self.acquire_checked(txn_id, resource, mode, timeout_ms, &|| Ok(()))
    }

    /// `acquire` cuja espera termina com o erro de `check`, consultado a cada volta (KILL, cancelamento do cliente).
    pub fn acquire_checked(
        &self,
        txn_id: TxnId,
        resource: LockResource,
        mode: LockMode,
        timeout_ms: u64,
        check: &dyn Fn() -> CasResult<()>,
    ) -> CasResult<LockGrant> {
        // Check if this txn already holds an escalated table lock covering this fine-grained resource.
        if resource.is_fine_grained() {
            if let Some(table) = resource.table_name() {
                let table_res = LockResource::Table(table.to_string());
                if let Some(held_mode) = self.held_mode(txn_id, &table_res) {
                    if held_mode.subsumes(mode)
                        && matches!(held_mode, LockMode::Shared | LockMode::Exclusive)
                    {
                        return Ok(LockGrant {
                            txn_id,
                            resource: table_res,
                            mode: held_mode,
                            upgraded: false,
                            reentrant: true,
                            escalated: true,
                            waited: false,
                        });
                    }
                }
            }
        }

        if let LockResource::KeyRange(ref table, ref low, ref high) = resource {
            return self.acquire_key_range(txn_id, (table, low, high), mode, timeout_ms, check);
        }

        let grant = self.acquire_standard(txn_id, resource.clone(), mode, timeout_ms, check)?;

        // Check automatic lock escalation if this was a fine-grained Row/Page lock.
        if resource.counts_for_escalation() {
            if let Some(table) = resource.table_name() {
                if let Some(mut escalated_grant) = self.maybe_escalate(txn_id, table) {
                    escalated_grant.waited = grant.waited;
                    return Ok(escalated_grant);
                }
            }
        }

        Ok(grant)
    }

    fn acquire_standard(
        &self,
        txn_id: TxnId,
        resource: LockResource,
        mode: LockMode,
        timeout_ms: u64,
        check: &dyn Fn() -> CasResult<()>,
    ) -> CasResult<LockGrant> {
        let entry = self.get_or_create_entry(&resource);
        let deadline = if timeout_ms == u64::MAX { None } else { Instant::now().checked_add(Duration::from_millis(timeout_ms)) };

        let mut state = entry.state.lock().unwrap();

        // Check existing grant by this same transaction (re-entrancy or upgrade).
        let (target_mode, is_upgrade) = if let Some(existing) = state.grants.get_mut(&txn_id) {
            if existing.mode.subsumes(mode) {
                existing.ref_count = existing.ref_count.saturating_add(1);
                let granted_mode = existing.mode;
                drop(state);
                self.record_txn_lock(txn_id, resource.clone(), granted_mode);
                return Ok(LockGrant {
                    txn_id,
                    resource,
                    mode: granted_mode,
                    upgraded: false,
                    reentrant: true,
                    escalated: false,
                    waited: false,
                });
            }
            (existing.mode.combine(mode), true)
        } else {
            (mode, false)
        };

        // Fast path: check if grantable immediately.
        if can_grant_standard(&state, txn_id, target_mode, is_upgrade, None) {
            apply_grant_standard(&mut state, txn_id, target_mode);
            drop(state);
            self.record_txn_lock(txn_id, resource.clone(), target_mode);
            return Ok(LockGrant {
                txn_id,
                resource,
                mode: target_mode,
                upgraded: is_upgrade,
                reentrant: false,
                escalated: false,
                waited: false,
            });
        }

        // Non-blocking (timeout_ms == 0) never enters the queue, so it cannot be part of a deadlock.
        if timeout_ms == 0 {
            return Err(lock_timeout_error(&resource));
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        if is_upgrade {
            // Insert upgrades ahead of non-upgrade waiters (SQL Server conversion queue priority).
            let insert_pos = state
                .wait_queue
                .iter()
                .position(|w| !w.is_upgrade)
                .unwrap_or(state.wait_queue.len());
            state.wait_queue.insert(
                insert_pos,
                WaitRequest {
                    req_id,
                    txn_id,
                    mode: target_mode,
                    is_upgrade: true,
                },
            );
        } else {
            state.wait_queue.push_back(WaitRequest {
                req_id,
                txn_id,
                mode: target_mode,
                is_upgrade: false,
            });
        }

        loop {
            // 1. Update wait-for graph and run deadlock detection (Level 3 -> Level 4).
            let blockers = blockers_standard(&state, txn_id, target_mode, is_upgrade, req_id);
            let victim_wakeup = match self.check_deadlock_on_wait(
                txn_id,
                &blockers,
                &resource,
                WaitingTarget::Resource(Arc::clone(&entry)),
            ) {
                Ok(wakeup) => wakeup,
                Err(err) => {
                    remove_waiter_by_id(&mut state.wait_queue, req_id);
                    self.clear_wait_state(txn_id);
                    entry.cvar.notify_all();
                    drop(state);
                    return Err(err);
                }
            };
            if let Some(target) = victim_wakeup {
                target.notify_all();
            }

            // 2. Re-check if grantable now (another holder might have just released).
            if can_grant_standard(&state, txn_id, target_mode, is_upgrade, Some(req_id)) {
                remove_waiter_by_id(&mut state.wait_queue, req_id);
                apply_grant_standard(&mut state, txn_id, target_mode);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                self.record_txn_lock(txn_id, resource.clone(), target_mode);
                return Ok(LockGrant {
                    txn_id,
                    resource,
                    mode: target_mode,
                    upgraded: is_upgrade,
                    reentrant: false,
                    escalated: false,
                    waited: true,
                });
            }

            // 3. Check timeout.
            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                remove_waiter_by_id(&mut state.wait_queue, req_id);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                return Err(lock_timeout_error(&resource));
            }

            // 4. Wait on this resource's Condvar (capped slice guarantees immunity to victim wakeup races).
            let slice = deadline.map_or(Duration::from_millis(5), |deadline| {
                deadline.saturating_duration_since(now).min(Duration::from_millis(5))
            });
            let (guard, _) = entry.cvar.wait_timeout(state, slice).unwrap();
            state = guard;

            // Check if we were chosen as a deadlock victim while waiting.
            let stop = if self.take_victim_report(txn_id).is_some() {
                Err(deadlock_error(txn_id, &resource))
            } else {
                check()
            };
            if let Err(error) = stop {
                remove_waiter_by_id(&mut state.wait_queue, req_id);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                return Err(error);
            }
        }
    }

    fn acquire_key_range(
        &self,
        txn_id: TxnId,
        (table, low, high): (&str, &str, &str),
        mode: LockMode,
        timeout_ms: u64,
        check: &dyn Fn() -> CasResult<()>,
    ) -> CasResult<LockGrant> {
        let resource = LockResource::KeyRange(table.to_string(), low.to_string(), high.to_string());
        let entry = self.get_or_create_range_entry(table);
        let deadline = if timeout_ms == u64::MAX { None } else { Instant::now().checked_add(Duration::from_millis(timeout_ms)) };

        let mut state = entry.state.lock().unwrap();

        // Check existing exact-range grant by this same transaction (re-entrancy or upgrade).
        let (target_mode, is_upgrade) = if let Some(existing) = state
            .grants
            .iter_mut()
            .find(|g| g.txn_id == txn_id && g.low == low && g.high == high)
        {
            if existing.mode.subsumes(mode) {
                existing.ref_count = existing.ref_count.saturating_add(1);
                let granted_mode = existing.mode;
                drop(state);
                self.record_txn_lock(txn_id, resource.clone(), granted_mode);
                return Ok(LockGrant {
                    txn_id,
                    resource,
                    mode: granted_mode,
                    upgraded: false,
                    reentrant: true,
                    escalated: false,
                    waited: false,
                });
            }
            (existing.mode.combine(mode), true)
        } else {
            (mode, false)
        };

        if can_grant_range(&state, txn_id, low, high, target_mode, is_upgrade, None) {
            apply_grant_range(&mut state, txn_id, low, high, target_mode);
            drop(state);
            self.record_txn_lock(txn_id, resource.clone(), target_mode);
            return Ok(LockGrant {
                txn_id,
                resource,
                mode: target_mode,
                upgraded: is_upgrade,
                reentrant: false,
                escalated: false,
                waited: false,
            });
        }

        if timeout_ms == 0 {
            return Err(lock_timeout_error(&resource));
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let wait_req = RangeWaitRequest {
            req_id,
            txn_id,
            low: low.to_string(),
            high: high.to_string(),
            mode: target_mode,
            is_upgrade,
        };
        if is_upgrade {
            let pos = state
                .wait_queue
                .iter()
                .position(|w| !w.is_upgrade)
                .unwrap_or(state.wait_queue.len());
            state.wait_queue.insert(pos, wait_req);
        } else {
            state.wait_queue.push_back(wait_req);
        }

        loop {
            let blockers = blockers_range(&state, txn_id, low, high, target_mode, is_upgrade, req_id);
            let victim_wakeup = match self.check_deadlock_on_wait(
                txn_id,
                &blockers,
                &resource,
                WaitingTarget::RangeTable(Arc::clone(&entry)),
            ) {
                Ok(wakeup) => wakeup,
                Err(err) => {
                    remove_range_waiter_by_id(&mut state.wait_queue, req_id);
                    self.clear_wait_state(txn_id);
                    entry.cvar.notify_all();
                    drop(state);
                    return Err(err);
                }
            };
            if let Some(target) = victim_wakeup {
                target.notify_all();
            }

            if can_grant_range(&state, txn_id, low, high, target_mode, is_upgrade, Some(req_id)) {
                remove_range_waiter_by_id(&mut state.wait_queue, req_id);
                apply_grant_range(&mut state, txn_id, low, high, target_mode);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                self.record_txn_lock(txn_id, resource.clone(), target_mode);
                return Ok(LockGrant {
                    txn_id,
                    resource,
                    mode: target_mode,
                    upgraded: is_upgrade,
                    reentrant: false,
                    escalated: false,
                    waited: true,
                });
            }

            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                remove_range_waiter_by_id(&mut state.wait_queue, req_id);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                return Err(lock_timeout_error(&resource));
            }

            let slice = deadline.map_or(Duration::from_millis(5), |deadline| {
                deadline.saturating_duration_since(now).min(Duration::from_millis(5))
            });
            let (guard, _) = entry.cvar.wait_timeout(state, slice).unwrap();
            state = guard;

            let stop = if self.take_victim_report(txn_id).is_some() {
                Err(deadlock_error(txn_id, &resource))
            } else {
                check()
            };
            if let Err(err) = stop {
                remove_range_waiter_by_id(&mut state.wait_queue, req_id);
                self.clear_wait_state(txn_id);
                entry.cvar.notify_all();
                drop(state);
                return Err(err);
            }
        }
    }

    /// Attempts automatic lock escalation for `txn_id` on `table` when fine-grained locks
    /// reach `escalation_threshold`. Non-blocking (just like SQL Server).
    fn maybe_escalate(&self, txn_id: TxnId, table: &str) -> Option<LockGrant> {
        let threshold = self.escalation_threshold.load(Ordering::Relaxed);
        if threshold == 0 {
            return None;
        }

        let txn_arc = self.get_txn_held(txn_id)?;
        let (fine_resources, needs_exclusive) = {
            let held = txn_arc.lock().unwrap();
            // PERF: sem locks suficientes no total nao ha o que escalar; evita varrer todos os locks a cada aquisicao
            // (antes: O(locks) por linha => quadratico ate o limiar).
            if held.escalatable < threshold {
                return None;
            }
            let mut fine = Vec::new();
            let mut write = false;
            for (res, &mode) in &held.locks {
                if res.is_fine_grained() && res.table_name() == Some(table) {
                    fine.push(res.clone());
                    if mode.is_write_mode() {
                        write = true;
                    }
                }
            }
            if fine.iter().filter(|res| res.counts_for_escalation()).count() < threshold {
                return None;
            }
            (fine, write)
        };

        let table_mode = if needs_exclusive {
            LockMode::Exclusive
        } else {
            LockMode::Shared
        };
        let table_res = LockResource::Table(table.to_string());

        // Non-blocking acquisition of table-level S/X lock.
        if self.try_acquire_table_nonblocking(txn_id, &table_res, table_mode) {
            // Release all fine-grained locks for this table now that the table lock covers them.
            for res in fine_resources {
                self.release_force(txn_id, &res);
            }
            self.record_txn_lock(txn_id, table_res.clone(), table_mode);
            return Some(LockGrant {
                txn_id,
                resource: table_res,
                mode: table_mode,
                upgraded: false,
                reentrant: false,
                escalated: true,
                waited: false,
            });
        }

        None
    }

    fn try_acquire_table_nonblocking(
        &self,
        txn_id: TxnId,
        table_res: &LockResource,
        mode: LockMode,
    ) -> bool {
        let entry = self.get_or_create_entry(table_res);
        let mut state = entry.state.lock().unwrap();
        let (target_mode, is_upgrade) = if let Some(existing) = state.grants.get(&txn_id) {
            if existing.mode.subsumes(mode) {
                return true;
            }
            (existing.mode.combine(mode), true)
        } else {
            (mode, false)
        };

        if can_grant_standard(&state, txn_id, target_mode, is_upgrade, None) {
            apply_grant_standard(&mut state, txn_id, target_mode);
            return true;
        }
        false
    }

    /// Releases one reference of a lock held by `txn_id` on `resource`.
    /// When the reference count reaches 0, the lock is removed and waiting transactions are woken.
    pub fn release(&self, txn_id: TxnId, resource: &LockResource) -> bool {
        let fully_released = match resource {
            LockResource::KeyRange(table, low, high) => {
                if let Some(entry) = self.get_range_entry(table) {
                    let mut state = entry.state.lock().unwrap();
                    let mut removed = false;
                    let mut found = false;
                    if let Some(pos) = state
                        .grants
                        .iter()
                        .position(|g| g.txn_id == txn_id && g.low == *low && g.high == *high)
                    {
                        found = true;
                        if state.grants[pos].ref_count > 1 {
                            state.grants[pos].ref_count -= 1;
                        } else {
                            state.grants.remove(pos);
                            removed = true;
                            entry.cvar.notify_all();
                        }
                    }
                    if !found {
                        return false;
                    }
                    removed
                } else {
                    return false;
                }
            }
            _ => {
                if let Some(entry) = self.get_entry(resource) {
                    let mut state = entry.state.lock().unwrap();
                    let removed = match state.grants.get_mut(&txn_id) {
                        Some(g) => {
                            if g.ref_count > 1 {
                                g.ref_count -= 1;
                                false
                            } else {
                                state.grants.remove(&txn_id);
                                if !state.wait_queue.is_empty() {
                                    self.clear_wait_state(txn_id);
                                }
                                entry.cvar.notify_all();
                                true
                            }
                        }
                        None => return false,
                    };
                    removed
                } else {
                    return false;
                }
            }
        };

        if fully_released {
            if let Some(txn_arc) = self.get_txn_held(txn_id) {
                txn_arc.lock().unwrap().remove(resource);
            }
        }
        true
    }

    /// Force-releases a resource held by `txn_id` regardless of `ref_count`.
    fn release_force(&self, txn_id: TxnId, resource: &LockResource) {
        match resource {
            LockResource::KeyRange(table, low, high) => {
                if let Some(entry) = self.get_range_entry(table) {
                    let mut state = entry.state.lock().unwrap();
                    state
                        .grants
                        .retain(|g| !(g.txn_id == txn_id && g.low == *low && g.high == *high));
                    entry.cvar.notify_all();
                }
            }
            _ => {
                if let Some(entry) = self.get_entry(resource) {
                    let mut state = entry.state.lock().unwrap();
                    state.grants.remove(&txn_id);
                    entry.cvar.notify_all();
                }
                self.forget_unused(resource);
            }
        }
        if let Some(txn_arc) = self.get_txn_held(txn_id) {
            txn_arc.lock().unwrap().remove(resource);
        }
    }

    /// Releases ALL locks held by `txn_id` and cleans up its deadlock/wait-for metadata.
    pub fn release_all(&self, txn_id: TxnId) -> usize {
        let held_resources: Vec<LockResource> = {
            let txn_opt = self.txn_table.write().unwrap().remove(&txn_id);
            match txn_opt {
                Some(arc) => arc.lock().unwrap().locks.keys().cloned().collect(),
                None => Vec::new(),
            }
        };

        let count = held_resources.len();
        for res in &held_resources {
            match res {
                LockResource::KeyRange(table, low, high) => {
                    if let Some(entry) = self.get_range_entry(table) {
                        let mut state = entry.state.lock().unwrap();
                        state
                            .grants
                            .retain(|g| !(g.txn_id == txn_id && g.low == *low && g.high == *high));
                        state.wait_queue.retain(|w| w.txn_id != txn_id);
                        entry.cvar.notify_all();
                    }
                }
                _ => {
                    if let Some(entry) = self.get_entry(res) {
                        let mut state = entry.state.lock().unwrap();
                        state.grants.remove(&txn_id);
                        state.wait_queue.retain(|w| w.txn_id != txn_id);
                        entry.cvar.notify_all();
                    }
                    self.forget_unused(res);
                }
            }
        }

        // Unregister transaction from deadlock detector (Level 4).
        {
            let mut dl = self.deadlock.lock().unwrap();
            dl.detector.unregister_txn(txn_id);
            dl.victims.remove(&txn_id);
            dl.waiting_on.remove(&txn_id);
        }

        count
    }

    /// Consulta pontual para sondagens que não podem tomar a trava, inclusive se há espera.
    pub fn has_group_lock_activity(&self, database: &str, group: [u8; 16]) -> bool {
        let resource = LockResource::ConversationGroup(database.to_lowercase(), group);
        self.get_entry(&resource).is_some_and(|entry| {
            let state = entry.state.lock().unwrap();
            !state.grants.is_empty() || !state.wait_queue.is_empty()
        })
    }

    pub fn has_granted_lock(&self, resource: &LockResource) -> bool {
        self.get_entry(resource).is_some_and(|entry| !entry.state.lock().unwrap().grants.is_empty())
    }

    pub fn has_exclusive_lock(&self, resource: &LockResource) -> bool {
        self.get_entry(resource).is_some_and(|entry| entry.state.lock().unwrap().grants.values().any(|grant| grant.mode == LockMode::Exclusive))
    }

    /// Returns a snapshot of all currently granted and waiting locks (backs `sys.dm_tran_locks`).
    pub fn active_locks(&self) -> Vec<LockSnapshot> {
        let mut out = Vec::new();

        // Standard resource shards.
        for shard in &self.shards {
            let entries: Vec<Arc<ResourceEntry>> = {
                let guard = shard.read().unwrap();
                guard.values().cloned().collect()
            };
            for entry in entries {
                let state = entry.state.lock().unwrap();
                let res_type = entry.resource.resource_type().to_string();
                let res_desc = entry.resource.to_string();
                for (&txn_id, grant) in &state.grants {
                    out.push(LockSnapshot {
                        txn_id,
                        resource: entry.resource.clone(),
                        resource_type: res_type.clone(),
                        resource_description: res_desc.clone(),
                        mode: grant.mode,
                        status: LockStatus::Grant,
                        ref_count: grant.ref_count,
                    });
                }
                for w in &state.wait_queue {
                    out.push(LockSnapshot {
                        txn_id: w.txn_id,
                        resource: entry.resource.clone(),
                        resource_type: res_type.clone(),
                        resource_description: res_desc.clone(),
                        mode: w.mode,
                        status: if w.is_upgrade {
                            LockStatus::Convert
                        } else {
                            LockStatus::Wait
                        },
                        ref_count: 1,
                    });
                }
            }
        }

        // Key-range tables.
        let range_entries: Vec<Arc<RangeTableEntry>> = {
            let guard = self.range_tables.read().unwrap();
            guard.values().cloned().collect()
        };
        for entry in range_entries {
            let state = entry.state.lock().unwrap();
            for g in &state.grants {
                let res = LockResource::KeyRange(
                    entry.table.clone(),
                    g.low.clone(),
                    g.high.clone(),
                );
                out.push(LockSnapshot {
                    txn_id: g.txn_id,
                    resource_type: res.resource_type().to_string(),
                    resource_description: res.to_string(),
                    resource: res,
                    mode: g.mode,
                    status: LockStatus::Grant,
                    ref_count: g.ref_count,
                });
            }
            for w in &state.wait_queue {
                let res = LockResource::KeyRange(
                    entry.table.clone(),
                    w.low.clone(),
                    w.high.clone(),
                );
                out.push(LockSnapshot {
                    txn_id: w.txn_id,
                    resource_type: res.resource_type().to_string(),
                    resource_description: res.to_string(),
                    resource: res,
                    mode: w.mode,
                    status: if w.is_upgrade {
                        LockStatus::Convert
                    } else {
                        LockStatus::Wait
                    },
                    ref_count: 1,
                });
            }
        }

        out
    }

    // --- Internal helpers ---

    fn shard_index(resource: &LockResource) -> usize {
        let mut h = DefaultHasher::new();
        resource.hash(&mut h);
        (h.finish() as usize) % NUM_SHARDS
    }

    fn get_entry(&self, resource: &LockResource) -> Option<Arc<ResourceEntry>> {
        let idx = Self::shard_index(resource);
        self.shards[idx].read().unwrap().get(resource).cloned()
    }

    /// Tira do diretório o recurso sem dono, espera nem referência: um por chave gravada cresceria sem fim.
    fn forget_unused(&self, resource: &LockResource) {
        let mut shard = self.shards[Self::shard_index(resource)].write().unwrap();
        // Com o diretório preso ninguém obtém referência nova; contagem 1 é só a do próprio diretório.
        let unused = shard.get(resource).is_some_and(|entry| {
            Arc::strong_count(entry) == 1 && {
                let state = entry.state.lock().unwrap();
                state.grants.is_empty() && state.wait_queue.is_empty()
            }
        });
        if unused {
            shard.remove(resource);
        }
    }

    fn get_or_create_entry(&self, resource: &LockResource) -> Arc<ResourceEntry> {
        let idx = Self::shard_index(resource);
        if let Some(e) = self.shards[idx].read().unwrap().get(resource) {
            return Arc::clone(e);
        }
        let mut write = self.shards[idx].write().unwrap();
        Arc::clone(
            write
                .entry(resource.clone())
                .or_insert_with(|| Arc::new(ResourceEntry::new(resource.clone()))),
        )
    }

    fn get_range_entry(&self, table: &str) -> Option<Arc<RangeTableEntry>> {
        self.range_tables.read().unwrap().get(table).cloned()
    }

    fn get_or_create_range_entry(&self, table: &str) -> Arc<RangeTableEntry> {
        if let Some(e) = self.range_tables.read().unwrap().get(table) {
            return Arc::clone(e);
        }
        let mut write = self.range_tables.write().unwrap();
        Arc::clone(
            write
                .entry(table.to_string())
                .or_insert_with(|| Arc::new(RangeTableEntry::new(table.to_string()))),
        )
    }

    fn get_txn_held(&self, txn_id: TxnId) -> Option<Arc<Mutex<TxnHeldLocks>>> {
        self.txn_table.read().unwrap().get(&txn_id).cloned()
    }

    fn get_or_create_txn_held(&self, txn_id: TxnId) -> Arc<Mutex<TxnHeldLocks>> {
        if let Some(e) = self.txn_table.read().unwrap().get(&txn_id) {
            return Arc::clone(e);
        }
        let mut write = self.txn_table.write().unwrap();
        Arc::clone(
            write
                .entry(txn_id)
                .or_insert_with(|| Arc::new(Mutex::new(TxnHeldLocks::default()))),
        )
    }

    fn record_txn_lock(&self, txn_id: TxnId, resource: LockResource, mode: LockMode) {
        let txn_arc = self.get_or_create_txn_held(txn_id);
        txn_arc.lock().unwrap().insert(resource, mode);
    }

    fn held_mode(&self, txn_id: TxnId, resource: &LockResource) -> Option<LockMode> {
        let txn_arc = self.get_txn_held(txn_id)?;
        let held = txn_arc.lock().unwrap();
        held.locks.get(resource).copied()
    }

    /// Updates wait-for edges for `txn_id` and checks for deadlocks.
    /// - If `txn_id` itself is chosen as victim (or was already victimized), returns `Err(1205)`.
    /// - If another waiting txn is chosen as victim, marks it in `victims` and returns its
    ///   `WaitingTarget` so the caller can wake it immediately.
    fn check_deadlock_on_wait(
        &self,
        txn_id: TxnId,
        blockers: &[TxnId],
        resource: &LockResource,
        waiting_target: WaitingTarget,
    ) -> CasResult<Option<WaitingTarget>> {
        let mut dl = self.deadlock.lock().unwrap();
        if dl.victims.remove(&txn_id).is_some() {
            dl.detector.remove_waiter(txn_id);
            dl.waiting_on.remove(&txn_id);
            return Err(deadlock_error(txn_id, resource));
        }

        dl.waiting_on.insert(txn_id, waiting_target);
        dl.detector.add_wait(txn_id, blockers, resource.to_string());

        if let Some(report) = dl.detector.detect_for(txn_id) {
            if report.victim == txn_id {
                dl.detector.remove_waiter(txn_id);
                dl.waiting_on.remove(&txn_id);
                return Err(deadlock_error(txn_id, resource));
            } else {
                let victim = report.victim;
                dl.detector.remove_waiter(victim);
                dl.victims.insert(victim, report);
                let victim_target = dl.waiting_on.remove(&victim);
                return Ok(victim_target);
            }
        }

        Ok(None)
    }

    fn take_victim_report(&self, txn_id: TxnId) -> Option<DeadlockReport> {
        self.deadlock.lock().unwrap().victims.remove(&txn_id)
    }

    /// `txn_id` left a queue or released a lock. Edges pointing to it go too: a waiter only rewrites its own every 5 ms, and until
    /// then a new request from `txn_id` would close a false cycle. Edges still valid come back in the waiter's next round.
    /// Call with the resource state locked.
    fn clear_wait_state(&self, txn_id: TxnId) {
        let mut dl = self.deadlock.lock().unwrap();
        dl.detector.remove_edges(txn_id);
        dl.waiting_on.remove(&txn_id);
    }
}

impl Default for LockManager {
    fn default() -> Self {
        Self::new()
    }
}

fn can_grant_standard(
    state: &ResourceState,
    txn_id: TxnId,
    target_mode: LockMode,
    is_upgrade: bool,
    self_req_id: Option<u64>,
) -> bool {
    // Must be compatible with all OTHER granted holders.
    for (&holder, grant) in &state.grants {
        if holder != txn_id && !grant.mode.is_compatible(target_mode) {
            return false;
        }
    }
    // Check waiters strictly ahead in queue (FIFO fairness; upgrades only wait behind earlier incompatible upgrades).
    for w in &state.wait_queue {
        if Some(w.req_id) == self_req_id {
            break;
        }
        if w.txn_id == txn_id {
            continue;
        }
        if is_upgrade {
            if w.is_upgrade && !w.mode.is_compatible(target_mode) {
                return false;
            }
        } else if !w.mode.is_compatible(target_mode) {
            return false;
        }
    }
    true
}

fn apply_grant_standard(state: &mut ResourceState, txn_id: TxnId, target_mode: LockMode) {
    state
        .grants
        .entry(txn_id)
        .and_modify(|g| {
            g.mode = g.mode.combine(target_mode);
            g.ref_count = g.ref_count.saturating_add(1);
        })
        .or_insert(GrantedLock {
            mode: target_mode,
            ref_count: 1,
        });
}

fn blockers_standard(
    state: &ResourceState,
    txn_id: TxnId,
    target_mode: LockMode,
    is_upgrade: bool,
    self_req_id: u64,
) -> Vec<TxnId> {
    let mut blockers = Vec::new();
    for (&holder, grant) in &state.grants {
        if holder != txn_id && !grant.mode.is_compatible(target_mode) {
            blockers.push(holder);
        }
    }
    for w in &state.wait_queue {
        if w.req_id == self_req_id {
            break;
        }
        if w.txn_id == txn_id {
            continue;
        }
        let blocked_by_waiter = if is_upgrade {
            w.is_upgrade && !w.mode.is_compatible(target_mode)
        } else {
            !w.mode.is_compatible(target_mode)
        };
        if blocked_by_waiter && !blockers.contains(&w.txn_id) {
            blockers.push(w.txn_id);
        }
    }
    blockers
}

fn remove_waiter_by_id(queue: &mut VecDeque<WaitRequest>, req_id: u64) {
    if let Some(pos) = queue.iter().position(|w| w.req_id == req_id) {
        queue.remove(pos);
    }
}

fn can_grant_range(
    state: &RangeTableState,
    txn_id: TxnId,
    low: &str,
    high: &str,
    target_mode: LockMode,
    is_upgrade: bool,
    self_req_id: Option<u64>,
) -> bool {
    for g in &state.grants {
        if g.txn_id != txn_id
            && ranges_overlap(&g.low, &g.high, low, high)
            && !g.mode.is_compatible(target_mode)
        {
            return false;
        }
    }
    for w in &state.wait_queue {
        if Some(w.req_id) == self_req_id {
            break;
        }
        if w.txn_id == txn_id {
            continue;
        }
        if !ranges_overlap(&w.low, &w.high, low, high) {
            continue;
        }
        if is_upgrade {
            if w.is_upgrade && !w.mode.is_compatible(target_mode) {
                return false;
            }
        } else if !w.mode.is_compatible(target_mode) {
            return false;
        }
    }
    true
}

fn apply_grant_range(
    state: &mut RangeTableState,
    txn_id: TxnId,
    low: &str,
    high: &str,
    target_mode: LockMode,
) {
    if let Some(g) = state
        .grants
        .iter_mut()
        .find(|g| g.txn_id == txn_id && g.low == low && g.high == high)
    {
        g.mode = g.mode.combine(target_mode);
        g.ref_count = g.ref_count.saturating_add(1);
    } else {
        state.grants.push(RangeGrant {
            txn_id,
            low: low.to_string(),
            high: high.to_string(),
            mode: target_mode,
            ref_count: 1,
        });
    }
}

fn blockers_range(
    state: &RangeTableState,
    txn_id: TxnId,
    low: &str,
    high: &str,
    target_mode: LockMode,
    is_upgrade: bool,
    self_req_id: u64,
) -> Vec<TxnId> {
    let mut blockers = Vec::new();
    for g in &state.grants {
        if g.txn_id != txn_id
            && ranges_overlap(&g.low, &g.high, low, high)
            && !g.mode.is_compatible(target_mode)
            && !blockers.contains(&g.txn_id)
        {
            blockers.push(g.txn_id);
        }
    }
    for w in &state.wait_queue {
        if w.req_id == self_req_id {
            break;
        }
        if w.txn_id == txn_id || !ranges_overlap(&w.low, &w.high, low, high) {
            continue;
        }
        let blocked_by_waiter = if is_upgrade {
            w.is_upgrade && !w.mode.is_compatible(target_mode)
        } else {
            !w.mode.is_compatible(target_mode)
        };
        if blocked_by_waiter && !blockers.contains(&w.txn_id) {
            blockers.push(w.txn_id);
        }
    }
    blockers
}

fn remove_range_waiter_by_id(queue: &mut VecDeque<RangeWaitRequest>, req_id: u64) {
    if let Some(pos) = queue.iter().position(|w| w.req_id == req_id) {
        queue.remove(pos);
    }
}

fn lock_timeout_error(resource: &LockResource) -> CasError {
    CasError::Sql {
        number: 1222,
        message: format!("Lock request time out period exceeded on resource {}.", resource),
    }
}

fn deadlock_error(txn_id: TxnId, resource: &LockResource) -> CasError {
    CasError::Sql {
        number: 1205,
        message: format!(
            "Transaction (Process ID {}) was deadlocked on {} resources with another process and has been chosen as the deadlock victim. Rerun the transaction.",
            txn_id.0, resource
        ),
    }
}
