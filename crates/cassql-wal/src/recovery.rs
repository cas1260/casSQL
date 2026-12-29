use crate::{WalManager, WalRecord, WalRecordType};
use cassql_core::CasResult;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    pub last_checkpoint_lsn: Option<u64>,
    pub committed_txns: Vec<u64>,
    pub aborted_txns: Vec<u64>,
    pub uncommitted_txns: Vec<u64>,
    pub redo_records: Vec<WalRecord>,
    pub undo_records: Vec<WalRecord>,
    /// Transações com ROLLBACK parcial de versão anterior, que não registrava para onde as linhas voltaram.
    pub unlogged_rollbacks: HashSet<u64>,
    pub corrupted_tail_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub records_scanned: usize,
    pub last_checkpoint_lsn: Option<u64>,
    pub committed_txns: Vec<u64>,
    pub aborted_txns: Vec<u64>,
    pub uncommitted_txns: Vec<u64>,
    pub redo_applied: usize,
    pub undo_applied: usize,
    pub corrupted_tail_count: usize,
    pub plan: RecoveryPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxnOutcome {
    Active,
    Committed,
    Aborted,
}

#[derive(Debug, Default)]
struct TxnState {
    outcome: Option<TxnOutcome>,
    ops: Vec<WalRecord>,
    savepoints: Vec<(String, usize)>,
}

pub struct RecoveryEngine;

impl RecoveryEngine {
    pub fn analyze_and_plan(records: &[WalRecord]) -> RecoveryPlan {
        let mut last_checkpoint_lsn: Option<u64> = None;
        let mut txns: HashMap<u64, TxnState> = HashMap::new();
        let mut clr_undone_lsns: HashSet<u64> = HashSet::new();
        let mut unlogged_rollbacks: HashSet<u64> = HashSet::new();

        for rec in records {
            match &rec.rtype {
                WalRecordType::Checkpoint | WalRecordType::PartialCut => {
                    last_checkpoint_lsn = Some(
                        last_checkpoint_lsn.map_or(rec.lsn, |prev| prev.max(rec.lsn)),
                    );
                }
                WalRecordType::Begin => {
                    // O número da transação recomeça quando o motor abre sem descartar o WAL (checkpoint Raft).
                    txns.insert(rec.txn_id, TxnState { outcome: Some(TxnOutcome::Active), ..Default::default() });
                }
                WalRecordType::Insert { .. }
                | WalRecordType::Update { .. }
                | WalRecordType::Relocate { .. }
                | WalRecordType::Delete { .. }
                | WalRecordType::CreateTable { .. }
                | WalRecordType::DropTable { .. } => {
                    let st = txns.entry(rec.txn_id).or_default();
                    if st.outcome.is_none() {
                        st.outcome = Some(TxnOutcome::Active);
                    }
                    st.ops.push(rec.clone());
                }
                WalRecordType::Savepoint { name } => {
                    let st = txns.entry(rec.txn_id).or_default();
                    if st.outcome.is_none() {
                        st.outcome = Some(TxnOutcome::Active);
                    }
                    let pos = st.ops.len();
                    st.savepoints.push((name.clone(), pos));
                }
                WalRecordType::RollbackTo { name, since } => {
                    let st = txns.entry(rec.txn_id).or_default();
                    let target_len = match since {
                        Some(lsn) if *lsn > 0 => {
                            let target = st.ops.partition_point(|r| r.lsn < *lsn);
                            st.savepoints.retain(|(_, pos)| *pos <= target);
                            Some(target)
                        }
                        _ => st.savepoints.iter().rposition(|(n, _)| n == name).map(|i| {
                            st.savepoints.truncate(i + 1);
                            st.savepoints[i].1
                        }),
                    };
                    if let Some(target_len) = target_len {
                        let undone = st.ops.split_off(target_len);
                        if since.is_some() {
                            // O que desfez as linhas também está no WAL, depois delas; do DDL, só o resultado, já no disco.
                            st.ops.extend(undone.into_iter()
                                .filter(|r| !matches!(r.rtype, WalRecordType::CreateTable { .. } | WalRecordType::DropTable { .. })));
                        } else {
                            // Os avisos de linhas movidas continuam valendo para o que veio antes do savepoint.
                            st.ops.extend(undone.into_iter().filter(|r| matches!(r.rtype, WalRecordType::Clr { .. })));
                            unlogged_rollbacks.insert(rec.txn_id);
                        }
                    }
                }
                // Aviso de linhas que mudaram de lugar: vale para os registros anteriores da transação (nenhum LSN é 0).
                WalRecordType::Clr { undo_lsn: 0, .. } => txns.entry(rec.txn_id).or_default().ops.push(rec.clone()),
                WalRecordType::Clr { undo_lsn, .. } => {
                    clr_undone_lsns.insert(*undo_lsn);
                    if let Some(st) = txns.get_mut(&rec.txn_id) {
                        st.ops.retain(|r| r.lsn != *undo_lsn);
                    }
                }
                WalRecordType::Commit => {
                    let st = txns.entry(rec.txn_id).or_default();
                    st.outcome = Some(TxnOutcome::Committed);
                }
                WalRecordType::Abort => {
                    let st = txns.entry(rec.txn_id).or_default();
                    st.outcome = Some(TxnOutcome::Aborted);
                    st.ops.clear();
                    st.savepoints.clear();
                }
            }
        }

        let mut committed_txns = Vec::new();
        let mut aborted_txns = Vec::new();
        let mut uncommitted_txns = Vec::new();
        let mut redo_records = Vec::new();
        let mut undo_records = Vec::new();

        let ckpt_lsn = last_checkpoint_lsn.unwrap_or(0);

        for (&txn_id, st) in &txns {
            match st.outcome.unwrap_or(TxnOutcome::Active) {
                TxnOutcome::Committed => {
                    committed_txns.push(txn_id);
                    for rec in &st.ops {
                        if rec.lsn > ckpt_lsn && !clr_undone_lsns.contains(&rec.lsn) {
                            redo_records.push(rec.clone());
                        }
                    }
                }
                TxnOutcome::Aborted => {
                    aborted_txns.push(txn_id);
                }
                TxnOutcome::Active => {
                    uncommitted_txns.push(txn_id);
                    for rec in &st.ops {
                        if !clr_undone_lsns.contains(&rec.lsn) {
                            undo_records.push(rec.clone());
                        }
                    }
                }
            }
        }

        committed_txns.sort_unstable();
        aborted_txns.sort_unstable();
        uncommitted_txns.sort_unstable();

        // Redo runs in ascending LSN order; Undo runs in reverse (descending) LSN order.
        redo_records.sort_by_key(|r| r.lsn);
        undo_records.sort_by_key(|r| std::cmp::Reverse(r.lsn));

        RecoveryPlan {
            last_checkpoint_lsn,
            committed_txns,
            aborted_txns,
            uncommitted_txns,
            redo_records,
            undo_records,
            unlogged_rollbacks,
            corrupted_tail_count: 0,
        }
    }

    pub fn recover_from_wal<FR, FU>(
        wal: &WalManager,
        mut apply_redo: FR,
        mut apply_undo: FU,
    ) -> CasResult<RecoveryReport>
    where
        FR: FnMut(&WalRecord) -> CasResult<()>,
        FU: FnMut(&WalRecord) -> CasResult<()>,
    {
        let read_res = wal.read_all_with_stats()?;
        let records_scanned = read_res.records.len();
        let mut plan = Self::analyze_and_plan(&read_res.records);
        plan.corrupted_tail_count = read_res.corrupted_tail_count;

        let mut redo_applied = 0usize;
        for rec in &plan.redo_records {
            apply_redo(rec)?;
            redo_applied += 1;
        }

        let mut undo_applied = 0usize;
        for rec in &plan.undo_records {
            apply_undo(rec)?;
            undo_applied += 1;
        }

        Ok(RecoveryReport {
            records_scanned,
            last_checkpoint_lsn: plan.last_checkpoint_lsn,
            committed_txns: plan.committed_txns.clone(),
            aborted_txns: plan.aborted_txns.clone(),
            uncommitted_txns: plan.uncommitted_txns.clone(),
            redo_applied,
            undo_applied,
            corrupted_tail_count: plan.corrupted_tail_count,
            plan,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_wal(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cassql_recovery_{}_{}_{}.log",
            name,
            std::process::id(),
            n
        ))
    }

    /// O desfazer registrado linha a linha fica no plano; o DDL desfeito sai, até o savepoint certo entre os de mesmo nome.
    #[test]
    fn rollback_parcial_registrado_entra_no_undo() {
        let insert = |n: u8| WalRecordType::Insert { table: "t".into(), data: vec![n], rid: Some((0, n as u16)) };
        let delete = |n: u8| WalRecordType::Delete { table: "t".into(), page_id: 0, slot_id: n as u16, before: vec![n] };
        let save = |name: &str| WalRecordType::Savepoint { name: name.into() };
        let back = |name: &str, since| WalRecordType::RollbackTo { name: name.into(), since: Some(since) };
        let types = [
            WalRecordType::Begin, insert(1), save("s"), WalRecordType::DropTable { table: "a".into() }, save("x"), insert(2), save("s"),
            delete(2), back("x", 0), back("s", 0),
            // Comando com erro: sem savepoint, só o LSN do início dele.
            insert(3), delete(3), back("comando", 11),
        ];
        let records: Vec<_> = types.into_iter().zip(1..).map(|(rtype, lsn)| WalRecord { lsn, txn_id: 1, rtype }).collect();
        let plan = RecoveryEngine::analyze_and_plan(&records);
        assert_eq!(plan.undo_records.iter().map(|r| r.lsn).collect::<Vec<_>>(), [12, 11, 8, 6, 2]);
        assert!(plan.unlogged_rollbacks.is_empty());
    }

    #[test]
    fn test_aries_simulated_crash_redo_undo_savepoint_clr_and_corrupt_tail() {
        let path = temp_wal("crash");

        let (lsn_t2_ins, lsn_t2_upd_good, lsn_t4_ins_a, lsn_t4_del_c, lsn_t5_ins_a, lsn_ckpt) = {
            let mut wal = WalManager::open(path.clone()).unwrap();

            // Txn 1: committed BEFORE checkpoint -> no redo, no undo
            wal.append(1, WalRecordType::Begin).unwrap();
            wal.append(
                1,
                WalRecordType::Insert {
                    table: "acct".into(),
                    data: b"t1_pre_ckpt".to_vec(),
                    rid: None,
                },
            )
            .unwrap();
            wal.append(1, WalRecordType::Commit).unwrap();

            // Txn 4 starts BEFORE checkpoint and never commits -> must undo ALL active ops
            wal.append(4, WalRecordType::Begin).unwrap();
            let lsn_t4_ins_a = wal
                .append(
                    4,
                    WalRecordType::Insert {
                        table: "acct".into(),
                        data: b"t4_a".to_vec(),
                        rid: None,
                    },
                )
                .unwrap();

            // Checkpoint
            let lsn_ckpt = wal.append(0, WalRecordType::Checkpoint).unwrap();

            // Txn 2: committed AFTER checkpoint with Savepoint + RollbackTo
            wal.append(2, WalRecordType::Begin).unwrap();
            let lsn_t2_ins = wal
                .append(
                    2,
                    WalRecordType::Insert {
                        table: "acct".into(),
                        data: b"t2_row".to_vec(),
                        rid: None,
                    },
                )
                .unwrap();
            wal.append(2, WalRecordType::Savepoint { name: "sp1".into() })
                .unwrap();
            wal.append(
                2,
                WalRecordType::Update {
                    table: "acct".into(),
                    page_id: 1,
                    slot_id: 0,
                    before: b"t2_row".to_vec(),
                    after: b"t2_rolled_back".to_vec(),
                },
            )
            .unwrap();
            wal.append(2, WalRecordType::RollbackTo { name: "sp1".into(), since: None })
                .unwrap();
            let lsn_t2_upd_good = wal
                .append(
                    2,
                    WalRecordType::Update {
                        table: "acct".into(),
                        page_id: 1,
                        slot_id: 0,
                        before: b"t2_row".to_vec(),
                        after: b"t2_final".to_vec(),
                    },
                )
                .unwrap();
            wal.append(2, WalRecordType::Commit).unwrap();

            // Txn 3: explicitly aborted -> neither redo nor undo
            wal.append(3, WalRecordType::Begin).unwrap();
            wal.append(
                3,
                WalRecordType::Insert {
                    table: "acct".into(),
                    data: b"t3_aborted".to_vec(),
                    rid: None,
                },
            )
            .unwrap();
            wal.append(3, WalRecordType::Abort).unwrap();

            // Txn 4 continues after checkpoint with a savepoint rollback, then crashes
            wal.append(4, WalRecordType::Savepoint { name: "s4".into() })
                .unwrap();
            wal.append(
                4,
                WalRecordType::Insert {
                    table: "acct".into(),
                    data: b"t4_b_rolled_back".to_vec(),
                    rid: None,
                },
            )
            .unwrap();
            wal.append(4, WalRecordType::RollbackTo { name: "s4".into(), since: None })
                .unwrap();
            let lsn_t4_del_c = wal
                .append(
                    4,
                    WalRecordType::Delete {
                        table: "acct".into(),
                        page_id: 2,
                        slot_id: 3,
                        before: b"t4_c".to_vec(),
                    },
                )
                .unwrap();

            // Txn 5: uncommitted, crashed mid-undo after writing a CLR for its 2nd op
            wal.append(5, WalRecordType::Begin).unwrap();
            let lsn_t5_ins_a = wal
                .append(
                    5,
                    WalRecordType::Insert {
                        table: "acct".into(),
                        data: b"t5_a".to_vec(),
                        rid: None,
                    },
                )
                .unwrap();
            let lsn_t5_ins_b = wal
                .append(
                    5,
                    WalRecordType::Insert {
                        table: "acct".into(),
                        data: b"t5_b_already_undone".to_vec(),
                        rid: None,
                    },
                )
                .unwrap();
            wal.append(
                5,
                WalRecordType::Clr {
                    undo_lsn: lsn_t5_ins_b,
                    table: "acct".into(),
                },
            )
            .unwrap();

            wal.flush().unwrap();

            // Simulate torn power-loss write at the tail of the WAL
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[50, 0, 0, 0, 0x12, 0x34, 0x56, 0x78, b'{', b'"'])
                .unwrap();
            f.sync_all().unwrap();

            (
                lsn_t2_ins,
                lsn_t2_upd_good,
                lsn_t4_ins_a,
                lsn_t4_del_c,
                lsn_t5_ins_a,
                lsn_ckpt,
            )
        };

        // Reopen WAL and run ARIES recovery
        let wal = WalManager::open(path.clone()).unwrap();
        let mut redone_lsns = Vec::new();
        let mut undone_lsns = Vec::new();

        let report = RecoveryEngine::recover_from_wal(
            &wal,
            |rec| {
                redone_lsns.push(rec.lsn);
                Ok(())
            },
            |rec| {
                undone_lsns.push(rec.lsn);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(report.last_checkpoint_lsn, Some(lsn_ckpt));
        assert_eq!(report.committed_txns, vec![1, 2]);
        assert_eq!(report.aborted_txns, vec![3]);
        assert_eq!(report.uncommitted_txns, vec![4, 5]);
        assert_eq!(report.corrupted_tail_count, 1);

        // Redo: ONLY Txn 2's surviving post-checkpoint ops in ascending LSN order
        assert_eq!(redone_lsns, vec![lsn_t2_ins, lsn_t2_upd_good]);
        assert_eq!(report.redo_applied, 2);

        // Undo: Txn 4 & Txn 5 surviving ops in reverse LSN order (excluding savepoint-rolled-back & CLR-undone)
        assert_eq!(undone_lsns, vec![lsn_t5_ins_a, lsn_t4_del_c, lsn_t4_ins_a]);
        assert_eq!(report.undo_applied, 3);

        let _ = std::fs::remove_file(&path);
    }
}
