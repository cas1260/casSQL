pub mod recovery;

pub use recovery::{RecoveryEngine, RecoveryPlan, RecoveryReport};

use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalRecordType {
    Begin,
    Commit,
    Abort,
    Insert {
        table: String,
        data: Vec<u8>,
        /// Página e slot. Ausente até a 0.2.0, que ignora o campo ao ler.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rid: Option<(u64, u16)>,
    },
    Checkpoint,
    PartialCut,
    Update {
        table: String,
        page_id: u64,
        slot_id: u16,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    Relocate {
        table: String,
        from_page_id: u64,
        from_slot_id: u16,
        to_page_id: u64,
        to_slot_id: u16,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    Delete {
        table: String,
        page_id: u64,
        slot_id: u16,
        before: Vec<u8>,
    },
    CreateTable {
        table: String,
    },
    DropTable {
        table: String,
    },
    Savepoint {
        name: String,
    },
    RollbackTo {
        name: String,
        /// Primeiro LSN desfeito (0: o do savepoint `name`). Presente quando o próprio desfazer foi registrado, linha a linha.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
    },
    Clr {
        undo_lsn: u64,
        table: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalRecord {
    pub lsn: u64,
    pub txn_id: u64,
    pub rtype: WalRecordType,
}

#[derive(Debug, Clone)]
pub struct WalReadResult {
    pub records: Vec<WalRecord>,
    pub corrupted_tail_count: usize,
    pub valid_bytes_len: u64,
}


// PERF: buffer de escrita do log (antes 8 KB com flush por registro = 1 syscall por linha).
const WAL_BUF_BYTES: usize = 64 * 1024;

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&crc32fast::hash(bytes).to_le_bytes())?;
    writer.write_all(bytes)
}

/// WAL mínimo de uma imagem cujo checkpoint já inclui todas as transações confirmadas.
pub fn checkpoint_image() -> CasResult<Vec<u8>> {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &serde_json::to_vec(&WalRecord { lsn: 1, txn_id: 0, rtype: WalRecordType::Checkpoint })?)?;
    Ok(bytes)
}

pub struct WalManager {
    path: PathBuf,
    next_lsn: u64,
    writer: Option<BufWriter<File>>,
    // PERF: tamanho aproximado do arquivo (bytes).
    approx_len: u64,
    // PERF: ha bytes anexados que ainda nao passaram por fsync (flush() sem novidade nao paga fsync).
    unsynced: bool,
    recovery_required: Option<String>,
    // Ligado pela primeira falha de gravação; o armazenamento o consulta antes de gravar páginas.
    write_failed: Arc<AtomicBool>,
    // Desfeitas na memória, mas ainda sem poder gravar o desfazer: o Abort delas vem antes de qualquer outra confirmação.
    pending_aborts: Vec<u64>,
    next_partial_cut_bytes: u64,
}

impl WalManager {
    pub fn open(path: PathBuf) -> CasResult<Self> {
        if !path.try_exists()? {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            File::create(&path)?;
        }

        let scan = Self::scan_file(&path)?;
        let next = scan
            .records
            .iter()
            .map(|r| r.lsn)
            .max()
            .map_or(1, |m| m + 1);

        let file = open_append(&path)?;
        let approx_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let writer = BufWriter::with_capacity(WAL_BUF_BYTES, file);
        Ok(Self {
            path,
            next_lsn: next,
            writer: Some(writer),
            approx_len,
            unsynced: false,
            recovery_required: None,
            write_failed: Arc::default(),
            pending_aborts: Vec::new(),
            next_partial_cut_bytes: 0,
        })
    }

    fn scan_file(path: &Path) -> CasResult<WalReadResult> {
        let f = File::open(path)?;
        let mut r = BufReader::new(f);
        let mut buf = Vec::new();
        r.read_to_end(&mut buf)?;
        Self::parse_frames(&buf)
    }

    fn parse_frames(buf: &[u8]) -> CasResult<WalReadResult> {
        let mut records = Vec::new();
        let mut corrupted_tail_count = 0usize;
        let mut pos = 0usize;

        while pos < buf.len() {
            // Standard CRC32 frame: [len: u32 LE][crc32: u32 LE][payload: len bytes]
            if pos + 8 <= buf.len() {
                let len = u32::from_le_bytes([
                    buf[pos],
                    buf[pos + 1],
                    buf[pos + 2],
                    buf[pos + 3],
                ]) as usize;
                let stored_crc = u32::from_le_bytes([
                    buf[pos + 4],
                    buf[pos + 5],
                    buf[pos + 6],
                    buf[pos + 7],
                ]);

                if len > 0 {
                    if let Some(end) = pos.checked_add(8).and_then(|p| p.checked_add(len)) {
                        if end <= buf.len() {
                            let payload = &buf[pos + 8..end];
                            if crc32fast::hash(payload) == stored_crc {
                                // Registro inteiro que não se entende não é cauda danificada: cortá-lo perderia os seguintes.
                                records.push(serde_json::from_slice::<WalRecord>(payload).map_err(|e| CasError::Storage(format!(
                                    "O caswal.log tem um registro íntegro em formato desconhecido na posição {pos}: {e}. Nada foi alterado."
                                )))?);
                                pos = end;
                                continue;
                            }
                        }
                    }

                    // Backward-tolerant fallback for legacy pre-CRC frames: [len: u32 LE][json]
                    if buf[pos + 4] == b'{' {
                        if let Some(legacy_end) =
                            pos.checked_add(4).and_then(|p| p.checked_add(len))
                        {
                            if legacy_end <= buf.len() {
                                let payload = &buf[pos + 4..legacy_end];
                                if let Ok(rec) = serde_json::from_slice::<WalRecord>(payload) {
                                    records.push(rec);
                                    pos = legacy_end;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            // Truncated or corrupted tail frame
            corrupted_tail_count += 1;
            break;
        }

        Ok(WalReadResult {
            records,
            corrupted_tail_count,
            valid_bytes_len: pos as u64,
        })
    }

    pub fn ensure_ready(&self) -> CasResult<()> {
        if let Some(message) = &self.recovery_required {
            return Err(CasError::Storage(message.clone()));
        }
        Ok(())
    }

    pub fn failure_flag(&self) -> Arc<AtomicBool> {
        self.write_failed.clone()
    }

    /// Como `ensure_ready`, e sem falha de gravação anterior. A leitura não depende disto.
    pub fn ensure_writable(&self) -> CasResult<()> {
        self.ensure_ready()?;
        if self.write_failed.load(Ordering::SeqCst) {
            return Err(CasError::Storage("Falha anterior ao gravar o caswal.log. Gravação suspensa até reiniciar o motor.".into()));
        }
        Ok(())
    }

    fn written<T>(&self, result: std::io::Result<T>) -> CasResult<T> {
        result.map_err(|e| {
            self.write_failed.store(true, Ordering::SeqCst);
            e.into()
        })
    }

    pub fn require_recovery(&mut self, message: String) {
        self.recovery_required.get_or_insert(message);
    }

    /// O chamador já gravou no disco tudo o que a transação mudou. O Checkpoint vai antes do Commit, no mesmo fsync: a queda
    /// entre os dois desfaz a transação, e a queda depois do Commit não refaz o que já está nas páginas (o redo de INSERT
    /// procura a linha pelo conteúdo e duplicaria a que foi alterada depois).
    pub fn commit(&mut self, txn_id: u64) -> CasResult<()> {
        self.resolve_aborts()?;
        self.flush()?;
        // A partir do envio do marcador, o disco pode contê-lo mesmo se o SO retornar erro.
        if let Err(err) = self.append(0, WalRecordType::Checkpoint)
            .and_then(|_| self.append(txn_id, WalRecordType::Commit))
            .and_then(|_| self.flush())
        {
            self.require_recovery(format!(
                "COMMIT da transação {txn_id} com resultado indeterminado: {err}. Reinicie o motor para recuperar o WAL."
            ));
            return self.ensure_ready();
        }
        Ok(())
    }

    /// Como no `commit`, o desfazer inteiro já está no disco: nada anterior ao Checkpoint precisa ser refeito.
    pub fn abort(&mut self, txn_id: u64) -> CasResult<()> {
        self.append(0, WalRecordType::Checkpoint)?;
        self.append(txn_id, WalRecordType::Abort)?;
        self.flush()
    }

    pub fn has_pending_aborts(&self) -> bool {
        !self.pending_aborts.is_empty()
    }

    pub fn defer_abort(&mut self, txn_id: u64) {
        self.pending_aborts.push(txn_id);
    }

    /// Como no `abort`: só chamar com o desfazer delas já gravado, e antes de cortar o log.
    pub fn resolve_aborts(&mut self) -> CasResult<()> {
        if self.pending_aborts.is_empty() {
            return Ok(());
        }
        // Na ordem de chegada: numa queda, quem fica por desfazer é a mais nova, e não uma anterior por cima dela.
        for i in 0..self.pending_aborts.len() {
            self.append(0, WalRecordType::Checkpoint)?;
            self.append(self.pending_aborts[i], WalRecordType::Abort)?;
        }
        self.flush()?;
        self.pending_aborts.clear();
        Ok(())
    }

    pub fn append(&mut self, txn_id: u64, rtype: WalRecordType) -> CasResult<u64> {
        self.ensure_writable()?;
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        let rec = WalRecord { lsn, txn_id, rtype };
        let bytes = serde_json::to_vec(&rec).map_err(|e| CasError::Serde(e.to_string()))?;
        let result = write_frame(self.writer.as_mut().unwrap(), &bytes);
        self.written(result)?;
        // PERF: sem flush por registro. O buffer vai ao SO em `flush_buffer()` (antes de uma pagina suja ser
        // evictada do buffer pool) e ao disco em `flush()` (commit).
        self.approx_len += 8 + bytes.len() as u64;
        self.unsynced = true;
        Ok(lsn)
    }

    /// PERF: entrega o buffer ao SO (sem fsync). Protocolo WAL: chamado antes de uma pagina suja ir ao arquivo de
    /// dados, para que o undo de transacoes nao confirmadas exista mesmo se o processo morrer.
    pub fn flush_buffer(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        let result = self.writer.as_mut().unwrap().flush();
        self.written(result)
    }

    /// PERF: tamanho aproximado do arquivo de log em bytes (zera em `truncate`).
    pub fn len_bytes(&self) -> u64 {
        self.approx_len
    }

    pub fn flush(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        let result = self.writer.as_mut().unwrap().flush();
        self.written(result)?;
        // PERF: sem bytes novos desde o ultimo fsync nao ha o que sincronizar.
        if self.unsynced {
            self.written(self.writer.as_ref().unwrap().get_ref().sync_all())?;
            self.unsynced = false;
        }
        Ok(())
    }

    pub fn read_all(&self) -> CasResult<Vec<WalRecord>> {
        Ok(self.read_all_with_stats()?.records)
    }

    pub fn read_all_with_stats(&self) -> CasResult<WalReadResult> {
        Self::scan_file(&self.path)
    }

    pub fn repair_tail(&mut self) -> CasResult<u64> {
        self.flush()?;
        let file_len = std::fs::metadata(&self.path)?.len();
        let scan = Self::scan_file(&self.path)?;
        if scan.valid_bytes_len < file_len {
            let f = OpenOptions::new().write(true).open(&self.path)?;
            f.set_len(scan.valid_bytes_len)?;
            f.sync_all()?;
            let append_file = open_append(&self.path)?;
            self.writer = Some(BufWriter::with_capacity(WAL_BUF_BYTES, append_file));
            self.approx_len = scan.valid_bytes_len;
            return Ok(file_len - scan.valid_bytes_len);
        }
        Ok(0)
    }

    pub fn truncate(&mut self) -> CasResult<()> {
        self.ensure_writable()?;
        // Arquivo preso por outro programa: nada mudou, e o log continua valendo como está.
        let f = OpenOptions::new().write(true).truncate(true).open(&self.path)?;
        let result = f.sync_all().and_then(|()| open_append(&self.path));
        let append_file = self.written(result)?;
        self.writer = Some(BufWriter::with_capacity(WAL_BUF_BYTES, append_file));
        self.next_lsn = 1;
        self.approx_len = 0;
        self.unsynced = false;
        self.next_partial_cut_bytes = 0;
        Ok(())
    }

    pub fn partial_cut_ready(&self) -> bool {
        self.approx_len >= self.next_partial_cut_bytes
    }

    /// O chamador já gravou o checkpoint completo e mantém catálogo e transações travados.
    pub fn truncate_keeping(&mut self, active: &[cassql_core::TxnId]) -> CasResult<Vec<WalRecord>> {
        self.flush()?;
        let scan = self.read_all_with_stats()?;
        if scan.corrupted_tail_count != 0 || !self.pending_aborts.is_empty() {
            return Err(CasError::Storage("WAL incompleto no corte parcial".into()));
        }
        let active: std::collections::HashSet<_> = active.iter().map(|tid| tid.0).collect();
        let retained: Vec<_> = scan.records.into_iter()
            .filter(|rec| active.contains(&rec.txn_id) && rec.rtype != WalRecordType::PartialCut).collect();
        let partial_cut = WalRecord { lsn: self.next_lsn, txn_id: 0, rtype: WalRecordType::PartialCut };
        self.next_lsn += 1;
        let tmp = self.path.with_extension("log.tmp");
        let new_len = {
            let file = OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
            let mut writer = BufWriter::with_capacity(WAL_BUF_BYTES, file);
            for record in retained.iter().chain(std::iter::once(&partial_cut)) {
                write_frame(&mut writer, &serde_json::to_vec(record)?)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            writer.get_ref().metadata()?.len()
        };
        drop(self.writer.take());
        let swap = cassql_core::replace::replace_file_durable(&tmp, &self.path);
        if swap.is_ok() {
            #[cfg(not(windows))]
            if let Some(parent) = self.path.parent() {
                let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
                self.written(File::open(parent).and_then(|directory| directory.sync_all()))?;
            }
        }
        let append_file = self.written(open_append(&self.path))?;
        self.writer = Some(BufWriter::with_capacity(WAL_BUF_BYTES, append_file));
        swap?;
        self.next_partial_cut_bytes = if new_len > self.approx_len / 2 { self.approx_len.saturating_mul(2) } else { 0 };
        self.approx_len = new_len;
        Ok(retained)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_wal(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cassql_wal_{}_{}_{}.log",
            name,
            std::process::id(),
            n
        ))
    }

    #[test]
    fn commit_sem_permissao_bloqueia_wal_ate_reabertura() {
        let path = temp_wal("commit");
        let mut wal = WalManager::open(path.clone()).unwrap();
        wal.append(1, WalRecordType::Begin).unwrap();
        wal.flush().unwrap();
        wal.writer = Some(BufWriter::new(File::open(&path).unwrap()));
        let err = wal.commit(1).unwrap_err();
        assert!(err.to_string().contains("indeterminado"));
        assert!(wal.append(1, WalRecordType::Abort).is_err());
        assert!(wal.append(2, WalRecordType::Begin).is_err());
        assert!(wal.truncate().is_err());
        drop(wal);
        let mut wal = WalManager::open(path.clone()).unwrap();
        assert_eq!(wal.read_all().unwrap().len(), 1);
        wal.ensure_ready().unwrap();
        wal.commit(1).unwrap();
        drop(wal);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_wal_relocate_and_legacy_update() {
        let legacy = br#"{"Update":{"table":"t","page_id":0,"slot_id":0,"before":[97],"after":[98]}}"#;
        let update: WalRecordType = serde_json::from_slice(legacy).unwrap();
        assert_eq!(serde_json::to_vec(&update).unwrap(), legacy);
        let relocate = WalRecordType::Relocate {
            table: "t".into(),
            from_page_id: 0,
            from_slot_id: 0,
            to_page_id: 1,
            to_slot_id: 2,
            before: b"b".to_vec(),
            after: b"xyz".to_vec(),
        };
        let path = temp_wal("relocate");
        {
            let mut wal = WalManager::open(path.clone()).unwrap();
            wal.append(1, update.clone()).unwrap();
            wal.append(1, relocate.clone()).unwrap();
            wal.flush().unwrap();
        }
        let records = WalManager::open(path.clone()).unwrap().read_all().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].rtype, update);
        assert_eq!(records[1].rtype, relocate);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_wal_crc32_roundtrip_and_flush() {
        let path = temp_wal("roundtrip");
        {
            let mut wal = WalManager::open(path.clone()).unwrap();
            assert_eq!(wal.append(1, WalRecordType::Begin).unwrap(), 1);
            assert_eq!(
                wal.append(1, WalRecordType::CreateTable { table: "t".into() })
                    .unwrap(),
                2
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::Insert {
                        table: "t".into(),
                        data: b"abc".to_vec(),
                        rid: None,
                    },
                )
                .unwrap(),
                3
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::Savepoint { name: "sp1".into() },
                )
                .unwrap(),
                4
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::Update {
                        table: "t".into(),
                        page_id: 0,
                        slot_id: 0,
                        before: b"abc".to_vec(),
                        after: b"xyz".to_vec(),
                    },
                )
                .unwrap(),
                5
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::RollbackTo { name: "sp1".into(), since: Some(0) },
                )
                .unwrap(),
                6
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::Clr {
                        undo_lsn: 5,
                        table: "t".into(),
                    },
                )
                .unwrap(),
                7
            );
            assert_eq!(
                wal.append(
                    1,
                    WalRecordType::Delete {
                        table: "t".into(),
                        page_id: 0,
                        slot_id: 0,
                        before: b"abc".to_vec(),
                    },
                )
                .unwrap(),
                8
            );
            assert_eq!(wal.append(1, WalRecordType::Commit).unwrap(), 9);
            assert_eq!(wal.append(0, WalRecordType::Checkpoint).unwrap(), 10);
            assert_eq!(
                wal.append(2, WalRecordType::DropTable { table: "t".into() })
                    .unwrap(),
                11
            );
            assert_eq!(wal.append(2, WalRecordType::Abort).unwrap(), 12);
            wal.flush().unwrap();
        }

        let wal = WalManager::open(path.clone()).unwrap();
        assert_eq!(wal.next_lsn(), 13);
        let res = wal.read_all_with_stats().unwrap();
        assert_eq!(res.records.len(), 12);
        assert_eq!(res.corrupted_tail_count, 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_wal_truncated_tail_and_crc_corruption() {
        let path = temp_wal("corrupt_tail");
        let mut wal = WalManager::open(path.clone()).unwrap();
        wal.append(1, WalRecordType::Begin).unwrap();
        wal.append(
            1,
            WalRecordType::Insert {
                table: "orders".into(),
                data: b"order1".to_vec(),
                rid: Some((0, 1)),
            },
        )
        .unwrap();
        wal.flush().unwrap();

        let valid_len = std::fs::metadata(&path).unwrap().len();

        // Append a valid 3rd record, then corrupt its payload
        wal.append(1, WalRecordType::Commit).unwrap();
        wal.flush().unwrap();
        {
            let mut bytes = std::fs::read(&path).unwrap();
            let last = bytes.len() - 2;
            bytes[last] ^= 0xFF;
            std::fs::write(&path, &bytes).unwrap();
        }

        let res = wal.read_all_with_stats().unwrap();
        assert_eq!(res.records.len(), 2);
        assert_eq!(res.corrupted_tail_count, 1);
        assert_eq!(res.valid_bytes_len, valid_len);

        // Repair tail and verify subsequent writes succeed cleanly
        let removed = wal.repair_tail().unwrap();
        assert!(removed > 0);
        assert_eq!(wal.read_all_with_stats().unwrap().corrupted_tail_count, 0);

        // Append truncated partial frame bytes
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[100, 0, 0, 0, 0xAA, 0xBB]).unwrap();
            f.sync_all().unwrap();
        }
        let res2 = wal.read_all_with_stats().unwrap();
        assert_eq!(res2.records.len(), 2);
        assert_eq!(res2.corrupted_tail_count, 1);

        let _ = std::fs::remove_file(&path);
    }

    fn commit_txn(wal: &mut WalManager, txn: u64) {
        wal.append(txn, WalRecordType::Begin).unwrap();
        wal.append(txn, WalRecordType::Insert { table: "t".into(), data: vec![txn as u8], rid: None }).unwrap();
        wal.append(txn, WalRecordType::Commit).unwrap();
        wal.flush().unwrap();
    }

    fn committed(path: &Path) -> Vec<u64> {
        let wal = WalManager::open(path.to_path_buf()).unwrap();
        let recs = wal.read_all().unwrap();
        recs.iter().filter(|r| r.rtype == WalRecordType::Commit).map(|r| r.txn_id).collect()
    }

    // Regressao: cauda truncada / CRC ruim no fim preserva commits anteriores; commits gravados apos a
    // recuperacao (open + repair_tail, como Engine::open) sobrevivem a reabertura seguinte.
    #[test]
    fn test_wal_corrupt_tail_then_new_commits_survive() {
        for mode in 0..2 {
            let path = temp_wal("tail_survive");
            {
                let mut wal = WalManager::open(path.clone()).unwrap();
                commit_txn(&mut wal, 1);
                commit_txn(&mut wal, 2);
                commit_txn(&mut wal, 3);
            }
            let mut bytes = std::fs::read(&path).unwrap();
            if mode == 0 {
                bytes.truncate(bytes.len() - 3); // frame do Commit de txn 3 cortado
            } else {
                let n = bytes.len() - 2;
                bytes[n] ^= 0xFF; // CRC do ultimo frame nao bate
            }
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(committed(&path), vec![1, 2]);

            {
                let mut wal = WalManager::open(path.clone()).unwrap();
                assert!(wal.repair_tail().unwrap() > 0);
                commit_txn(&mut wal, 4);
            }
            assert_eq!(committed(&path), vec![1, 2, 4]);
            let res = WalManager::open(path.clone()).unwrap().read_all_with_stats().unwrap();
            assert_eq!(res.corrupted_tail_count, 0);
            let _ = std::fs::remove_file(&path);
        }
    }

    // Regressao: WAL que comeca com lixo. A recuperacao descarta o lixo (nada valido antes dele) e os commits
    // gravados depois NAO podem ficar atras do lixo (o prototipo anexava ao fim e perdia tudo depois).
    #[test]
    fn registro_integro_desconhecido_nao_e_cortado() {
        let path = temp_wal("desconhecido");
        commit_txn(&mut WalManager::open(path.clone()).unwrap(), 1);
        let mut bytes = std::fs::read(&path).unwrap();
        let payload = br#"{"lsn":9,"txn_id":1,"rtype":"Futuro"}"#;
        bytes.extend((payload.len() as u32).to_le_bytes());
        bytes.extend(crc32fast::hash(payload).to_le_bytes());
        bytes.extend(payload);
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(WalManager::open(path.clone()), Err(CasError::Storage(_))));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_wal_garbage_head_then_new_commits_survive() {
        let path = temp_wal("garbage_head");
        std::fs::write(&path, b"\xDE\xAD\xBE\xEF garbage garbage garbage").unwrap();
        {
            let mut wal = WalManager::open(path.clone()).unwrap();
            assert_eq!(wal.read_all().unwrap().len(), 0);
            assert!(wal.repair_tail().unwrap() > 0);
            commit_txn(&mut wal, 10);
            commit_txn(&mut wal, 11);
        }
        assert_eq!(committed(&path), vec![10, 11]);
        {
            let mut wal = WalManager::open(path.clone()).unwrap();
            assert_eq!(wal.repair_tail().unwrap(), 0);
            commit_txn(&mut wal, 12);
        }
        assert_eq!(committed(&path), vec![10, 11, 12]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_wal_legacy_pre_crc_frame_tolerance() {
        let path = temp_wal("legacy");
        let rec = WalRecord {
            lsn: 1,
            txn_id: 7,
            rtype: WalRecordType::Begin,
        };
        let payload = serde_json::to_vec(&rec).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(&payload);
        std::fs::write(&path, &raw).unwrap();

        let wal = WalManager::open(path.clone()).unwrap();
        assert_eq!(wal.next_lsn(), 2);
        let recs = wal.read_all().unwrap();
        assert_eq!(recs, vec![rec]);

        let _ = std::fs::remove_file(&path);
    }
}
