use std::cell::RefCell;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

use chrono::{DateTime, FixedOffset, Local, Utc};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{CasError, CasResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetSeed {
    pub now_utc_micros: i64,
    pub utc_offset_secs: i32,
    pub seed: [u8; 32],
}

impl DetSeed {
    pub fn fresh() -> Self {
        let now = Local::now();
        let mut seed = [0; 32];
        OsRng.fill_bytes(&mut seed);
        Self {
            now_utc_micros: now.timestamp_micros(),
            utc_offset_secs: now.offset().local_minus_utc(),
            seed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DetContext {
    seed: Option<DetSeed>,
    counter: Arc<AtomicU64>,
    read_only: bool,
    local_query: bool,
}

thread_local! {
    static CONTEXT: RefCell<Option<DetContext>> = const { RefCell::new(None) };
    static QUERY_INTERRUPTED: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
}

struct RestoreContext(Option<DetContext>);

impl Drop for RestoreContext {
    fn drop(&mut self) {
        CONTEXT.replace(self.0.take());
    }
}

thread_local! {
    static SQL_V2: std::cell::Cell<Option<(u64, u16)>> = const { std::cell::Cell::new(None) };
    static SQL_V3: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SQL_V4_COMMAND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SQL_V4_COUNTERS: RefCell<Option<Vec<CounterChange>>> = const { RefCell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CounterKind { Identity, Sequence }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CounterKey { pub database_id: i32, pub object_id: i32, pub kind: CounterKind }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CounterChange {
    pub key: CounterKey,
    pub order: u64,
    pub value: i64,
    pub generated: bool,
    pub modified_at_ms: Option<i64>,
}

impl CounterChange {
    pub fn is_newer_than(&self, applied_order: u64) -> bool { self.order > applied_order }
}

pub fn raft_v4_counters<R>(f: impl FnOnce() -> R) -> (R, Vec<CounterChange>) {
    struct Restore(Option<Vec<CounterChange>>);
    impl Drop for Restore { fn drop(&mut self) { SQL_V4_COUNTERS.replace(self.0.take()); } }
    let _restore = Restore(SQL_V4_COUNTERS.replace(Some(Vec::new())));
    let value = f();
    (value, SQL_V4_COUNTERS.take().expect("captura de contadores Raft V4"))
}

pub fn captures_raft_v4_counters() -> bool { SQL_V4_COUNTERS.with_borrow(Option::is_some) }

pub fn record_raft_v4_counter(counter: CounterChange) {
    SQL_V4_COUNTERS.with_borrow_mut(|slot| {
        if let Some(changes) = slot { changes.push(counter); }
    });
}

/// O que foi gasto até aqui, sem encerrar a captura: um lote pode confirmar várias transações.
pub fn take_raft_v4_counters() -> Vec<CounterChange> {
    SQL_V4_COUNTERS.with_borrow_mut(|slot| slot.as_mut().map(std::mem::take).unwrap_or_default())
}

pub const RAFT_TXN_ID_BASE: u64 = 1 << 48;

pub fn raft_sql_v2_scope<R>(index: u64, f: impl FnOnce() -> R) -> R {
    struct RestoreVersion(Option<(u64, u16)>);
    impl Drop for RestoreVersion {
        fn drop(&mut self) { SQL_V2.set(self.0); }
    }
    let _restore = RestoreVersion(SQL_V2.replace(Some((index, 0))));
    f()
}

pub fn is_raft_sql_v2() -> bool {
    SQL_V2.get().is_some()
}

pub fn raft_sql_v3_scope<R>(index: u64, f: impl FnOnce() -> R) -> R {
    struct RestoreVersion(bool);
    impl Drop for RestoreVersion { fn drop(&mut self) { SQL_V3.set(self.0); } }
    let _restore = RestoreVersion(SQL_V3.replace(true));
    raft_sql_v2_scope(index, f)
}

pub fn is_raft_sql_v3() -> bool { SQL_V3.get() }

pub fn raft_sql_v4_command_scope<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore { fn drop(&mut self) { SQL_V4_COMMAND.set(self.0); } }
    let _restore = Restore(SQL_V4_COMMAND.replace(true));
    f()
}

pub fn is_raft_sql_v4_command() -> bool { SQL_V4_COMMAND.get() }

pub fn raft_transaction_id() -> Option<u64> {
    if !is_active() { return None; }
    let (index, ordinal) = SQL_V2.get()?;
    SQL_V2.set(Some((index, ordinal.checked_add(1).expect("transações em excesso na entrada Raft"))));
    let base = (i64::MAX as u64 - RAFT_TXN_ID_BASE) >> 16;
    assert!(index < base, "espaço de IDs de transação Raft esgotado");
    Some(RAFT_TXN_ID_BASE + (index << 16) + u64::from(ordinal))
}

pub fn enter<R>(ctx: Option<DetContext>, f: impl FnOnce() -> R) -> R {
    let _restore = RestoreContext(CONTEXT.replace(ctx));
    f()
}

pub fn current() -> Option<DetContext> {
    CONTEXT.with_borrow(Clone::clone)
}

pub fn scope<R>(seed: DetSeed, f: impl FnOnce() -> R) -> R {
    let (read_only, local_query) = CONTEXT.with_borrow(|ctx| ctx.as_ref().map_or((false, false), |ctx| (ctx.read_only, ctx.local_query)));
    enter(Some(DetContext { seed: Some(seed), counter: Arc::default(), read_only, local_query }), f)
}

pub fn read_only_scope<R>(f: impl FnOnce() -> R) -> R {
    let mut ctx = current().unwrap_or_else(|| DetContext {
        seed: None,
        counter: Arc::default(),
        read_only: true,
        local_query: false,
    });
    ctx.read_only = true;
    enter(Some(ctx), f)
}

fn current_seed() -> Option<DetSeed> {
    CONTEXT.with_borrow(|ctx| ctx.as_ref().and_then(|ctx| ctx.seed))
}

pub fn is_active() -> bool {
    current_seed().is_some()
}

pub fn local_query_scope<R>(interrupted: impl Fn() -> bool + 'static, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Box<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) { QUERY_INTERRUPTED.replace(self.0.take()); }
    }
    let _restore = Restore(QUERY_INTERRUPTED.replace(Some(Box::new(interrupted))));
    read_only_scope(|| {
        let mut ctx = current().expect("escopo somente leitura");
        ctx.local_query = true;
        enter(Some(ctx), f)
    })
}

pub fn is_local_query() -> bool {
    CONTEXT.with_borrow(|ctx| ctx.as_ref().is_some_and(|ctx| ctx.local_query))
}

pub fn check_local_query() -> CasResult<()> {
    if QUERY_INTERRUPTED.with_borrow(|check| check.as_ref().is_some_and(|check| check())) {
        return Err(CasError::Sql { number: 976, message: "Leitura Raft interrompida para liberar a instalação de cópia ou o encerramento.".into() });
    }
    Ok(())
}

pub fn now_utc() -> DateTime<Utc> {
    current_seed().map_or_else(Utc::now, |seed| {
        DateTime::from_timestamp_micros(seed.now_utc_micros).expect("instante do lote fora da faixa")
    })
}

pub fn now_local() -> DateTime<FixedOffset> {
    current_seed().map_or_else(|| Local::now().fixed_offset(), |seed| {
        let offset = FixedOffset::east_opt(seed.utc_offset_secs).expect("fuso do lote fora da faixa");
        now_utc().with_timezone(&offset)
    })
}

pub fn fill_bytes(buf: &mut [u8]) {
    CONTEXT.with_borrow(|current| {
        if let Some(ctx @ DetContext { seed: Some(seed), .. }) = current.as_ref() {
            for chunk in buf.chunks_mut(32) {
                let counter = ctx.counter.fetch_add(1, Ordering::Relaxed);
                let mut digest = Sha256::new();
                digest.update(seed.seed);
                digest.update(counter.to_le_bytes());
                chunk.copy_from_slice(&digest.finalize()[..chunk.len()]);
            }
        } else {
            OsRng.fill_bytes(buf);
        }
    });
}

pub fn sequence_position() -> Option<u64> {
    CONTEXT.with_borrow(|current| {
        let ctx = current.as_ref()?;
        ctx.seed?;
        Some(ctx.counter.load(Ordering::Relaxed))
    })
}

pub fn uuid_v4() -> Uuid {
    let mut bytes = [0; 16];
    fill_bytes(&mut bytes);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

pub fn random_f64() -> f64 {
    let mut bytes = [0; 8];
    fill_bytes(&mut bytes);
    (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
}

pub fn lock_timeout_ms(default_ms: u64) -> u64 {
    if is_active() { 0 } else { default_ms }
}

pub fn ensure_writable() -> CasResult<()> {
    if CONTEXT.with_borrow(|ctx| ctx.as_ref().is_some_and(|ctx| ctx.read_only)) {
        return Err(CasError::Sql {
            number: 3906,
            message: "Failed to update database because the cluster replica is read-only.".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ([u8; 40], Uuid, f64) {
        let mut bytes = [0; 40];
        fill_bytes(&mut bytes);
        let uuid = uuid_v4();
        assert_eq!(uuid.get_version_num(), 4);
        assert_eq!(uuid.get_variant(), uuid::Variant::RFC4122);
        let value = random_f64();
        assert!((0.0..1.0).contains(&value));
        (bytes, uuid, value)
    }

    #[test]
    fn seeded_and_unseeded_values() {
        let seed = DetSeed::fresh();
        assert_eq!(scope(seed, sample), scope(seed, sample));
        let a = sample();
        let b = sample();
        assert_ne!(a.0, b.0);
        assert_ne!(a.1, b.1);
        assert_ne!(a.2, b.2);
    }

    #[test]
    fn nested_scope_restores_clock_and_counter() {
        let seed = DetSeed::fresh();
        let expected = scope(seed, || (sample(), sample()));
        let actual = scope(seed, || {
            assert_eq!(now_utc().timestamp_micros(), seed.now_utc_micros);
            assert_eq!(now_local().offset().local_minus_utc(), seed.utc_offset_secs);
            assert_eq!(lock_timeout_ms(5000), 0);
            let first = sample();
            scope(DetSeed::fresh(), || { sample(); });
            assert_eq!(now_utc().timestamp_micros(), seed.now_utc_micros);
            (first, sample())
        });
        assert_eq!(actual, expected);
        assert!(!is_active());
        assert_eq!(lock_timeout_ms(5000), 5000);
    }

    #[test]
    fn panic_restores_context() {
        let seed = DetSeed::fresh();
        assert!(std::panic::catch_unwind(|| scope(seed, || panic!("teste"))).is_err());
        assert!(current().is_none());
    }

    #[test]
    fn another_thread_shares_counter() {
        let seed = DetSeed::fresh();
        let expected = scope(seed, || (sample(), sample(), sample()));
        let actual = scope(seed, || {
            let first = sample();
            let ctx = current();
            let second = std::thread::spawn(move || enter(ctx, sample)).join().unwrap();
            (first, second, sample())
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn read_only_is_preserved_by_seeded_scope() {
        read_only_scope(|| {
            assert!(!is_active());
            assert!(matches!(ensure_writable(), Err(CasError::Sql { number: 3906, .. })));
            scope(DetSeed::fresh(), || {
                assert!(matches!(ensure_writable(), Err(CasError::Sql { number: 3906, .. })));
            });
        });
        ensure_writable().unwrap();
    }
}
