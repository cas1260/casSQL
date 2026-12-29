//! Auditoria: eventos gravados em `security.json` junto da política e exportados depois ao JSONL.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};

use cassql_core::{CasResult, det};
use serde::{Deserialize, Serialize};

use crate::{AuditEvent, AuthManager, AuthState, sql_err};

// ponytail: cada gravação da política reescreve a fila inteira; se o limite precisar subir, a fila vai para arquivo próprio.
const MAX_PENDING_AUDIT: usize = 10_000;
/// Toda linha exportada de um evento pendente começa assim (`id` é o primeiro campo).
const ID_PREFIX: &[u8] = b"{\"id\":";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PendingAudit {
    id: String,
    #[serde(flatten)]
    event: AuditEvent,
}

#[derive(Default)]
pub(crate) struct AuditExport {
    /// Já sincronizados no JSONL; saem de `security.json` na próxima gravação da política.
    done: Mutex<HashSet<String>>,
    /// Um exportador por vez; os outros não esperam.
    exporting: Mutex<()>,
    /// Só a escrita, nunca o `sync_data`.
    writing: Mutex<()>,
    /// Entrada do JSONL sincronizada na pasta. Falso na abertura, inclusive após queda do processo.
    #[cfg(not(windows))]
    dir_synced: AtomicBool,
    /// Falso na abertura e depois de falha: o JSONL pode já ter parte dos pendentes.
    checked: AtomicBool,
}

impl AuthManager {
    /// Põe os eventos na política que vai ser gravada. Fila cheia recusa a mudança.
    ///
    /// No Raft, `security.json` e o aceite do comando têm de ser iguais em todas as réplicas, então nada
    /// pode depender do disco local: a fila guarda só os eventos da última mudança, e o nó que não
    /// conseguir exportá-los para (ver `export_pending`) antes de substituí-los.
    pub(crate) fn queue_audit(&self, state: &mut AuthState, events: impl ExactSizeIterator<Item = AuditEvent>) -> CasResult<()> {
        if det::is_active() {
            // O que veio de snapshot ou de uma execução anterior sai antes de ser descartado.
            self.export_pending();
            state.pending_audit.clear();
        } else {
            self.prune_audit(state);
        }
        if state.pending_audit.len() + events.len() > MAX_PENDING_AUDIT {
            return Err(sql_err(33204, format!(
                "A fila de auditoria pendente está cheia (limite de {MAX_PENDING_AUDIT} eventos): \
                 verifique a gravação de security_audit.log. Nenhuma permissão foi alterada."
            )));
        }
        for event in events {
            let mut id = [0u8; 16];
            det::fill_bytes(&mut id);
            state.pending_audit.push(PendingAudit { id: hex::encode(id), event });
        }
        Ok(())
    }

    pub(crate) fn prune_audit(&self, state: &mut AuthState) {
        if det::is_active() {
            return;
        }
        let done = self.audit.done.lock().unwrap_or_else(|e| e.into_inner());
        state.pending_audit.retain(|p| !done.contains(&p.id));
    }

    /// Depois de gravar `state`: esquece os identificadores que já saíram do arquivo.
    pub(crate) fn forget_audit(&self, state: &AuthState) {
        let kept: HashSet<&str> = state.pending_audit.iter().map(|p| p.id.as_str()).collect();
        self.audit.done.lock().unwrap_or_else(|e| e.into_inner()).retain(|id| kept.contains(id.as_str()));
    }

    /// Pendentes já gravados e ainda não exportados. Não usa a trava do estado.
    fn unexported(&self) -> Vec<PendingAudit> {
        let saved = self.saved.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.audit.done.lock().unwrap_or_else(|e| e.into_inner());
        saved.pending_audit.iter().filter(|p| !done.contains(&p.id)).cloned().collect()
    }

    /// Falha aqui não é erro do comando: o evento continua pendente para a próxima tentativa.
    /// No Raft a falha derruba o processo, como as demais falhas de durabilidade: o pendente fica em
    /// `security.json` e nenhum comando posterior o substitui.
    pub(crate) fn export_pending(&self) {
        // Confere de novo depois de soltar a vez: quem não a conseguiu pode ter deixado eventos.
        while !self.unexported().is_empty() {
            let _turn = match self.audit.exporting.try_lock() {
                Ok(turn) => turn,
                Err(TryLockError::Poisoned(turn)) => turn.into_inner(),
                // No Raft não se segue adiante com evento na mão de outro exportador.
                Err(TryLockError::WouldBlock) if det::is_active() => self.audit.exporting.lock().unwrap_or_else(|e| e.into_inner()),
                Err(TryLockError::WouldBlock) => return,
            };
            let batch = self.unexported();
            if let Err(error) = self.export_batch(&batch) {
                self.audit.checked.store(false, Ordering::SeqCst);
                tracing::warn!(%error, pending = batch.len(), "Auditoria não exportada; os eventos continuam pendentes");
                assert!(!det::is_active(), "falha de durabilidade da auditoria Raft: {error}");
                return;
            }
            self.audit.checked.store(true, Ordering::SeqCst);
            self.audit.done.lock().unwrap_or_else(|e| e.into_inner()).extend(batch.into_iter().map(|p| p.id));
        }
    }

    // ponytail: confere o JSONL inteiro (só na abertura e após falha), porque logons gravados depois empurram os
    // eventos para longe do fim; se o arquivo crescer demais, guardar a posição de partida por nó.
    fn export_batch(&self, batch: &[PendingAudit]) -> CasResult<()> {
        let present = if self.audit.checked.load(Ordering::SeqCst) { HashSet::new() } else { self.logged_ids()? };
        let mut lines = Vec::new();
        for pending in batch.iter().filter(|p| !present.contains(&p.id)) {
            serde_json::to_writer(&mut lines, pending)?;
            lines.push(b'\n');
        }
        // Sincroniza mesmo sem linha nova: a já presente pode ser a de um `sync_data` que falhou.
        // ponytail: há kernels que dão sucesso no segundo `fsync` sem ter gravado; fechar isso exige regravar a linha e aceitar repetição.
        self.write_audit(&lines)?.sync_data()?;
        Ok(())
    }

    /// Identificadores com linha inteira no JSONL.
    fn logged_ids(&self) -> CasResult<HashSet<String>> {
        let mut ids = HashSet::new();
        for line in self.audit_lines()? {
            let line = line?;
            if !line.starts_with(ID_PREFIX) {
                continue;
            }
            if let Ok(logged) = serde_json::from_slice::<PendingAudit>(&line) {
                ids.insert(logged.id);
            }
        }
        Ok(ids)
    }

    fn audit_lines(&self) -> io::Result<impl Iterator<Item = io::Result<Vec<u8>>>> {
        let file = match fs::File::open(&self.audit_path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(file.into_iter().flat_map(|file| BufReader::new(file).split(b'\n')))
    }

    /// Acrescenta linhas inteiras; um resto de escrita interrompida é encerrado antes, para não engolir a próxima.
    fn write_audit(&self, lines: &[u8]) -> io::Result<fs::File> {
        let _writing = self.audit.writing.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(not(windows))]
        let mut file = {
            let mut options = OpenOptions::new();
            options.read(true).append(true);
            let file = match options.open(&self.audit_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Mesmo se a abertura falhar, a criação pode ter chegado ao sistema de arquivos.
                    self.audit.dir_synced.store(false, Ordering::Relaxed);
                    options.create(true).open(&self.audit_path)?
                }
                result => result?,
            };
            if !self.audit.dir_synced.load(Ordering::Relaxed) {
                fs::File::open(&self.data_dir)?.sync_all()?;
                self.audit.dir_synced.store(true, Ordering::Relaxed);
            }
            file
        };
        #[cfg(windows)]
        let mut file = OpenOptions::new().create(true).read(true).append(true).open(&self.audit_path)?;
        if file.metadata()?.len() > 0 {
            let mut last = [0u8];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(lines)?;
        Ok(file)
    }

    pub(crate) fn append_audit(&self, event: &AuditEvent) -> CasResult<()> {
        self.export_pending();
        let mut line = serde_json::to_string(event)?;
        line.push('\n');
        self.write_audit(line.as_bytes())?.sync_data()?;
        Ok(())
    }

    /// Read all recorded audit events from `<data_dir>/security_audit.log`, plus those still pending export.
    pub fn read_audit_log(&self) -> CasResult<Vec<AuditEvent>> {
        // Antes de ler o arquivo: um evento exportado no meio não pode sumir das duas fontes.
        let mut pending = self.unexported();
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        for line in self.audit_lines()? {
            let line = line?;
            if line.trim_ascii().is_empty() {
                continue;
            }
            match serde_json::from_slice::<AuditEvent>(&line) {
                Ok(event) => events.push(event),
                Err(error) if error.is_eof() => {
                    tracing::warn!(%error, "Linha incompleta ignorada em security_audit.log");
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
            if line.starts_with(ID_PREFIX) {
                seen.insert(serde_json::from_slice::<PendingAudit>(&line)?.id);
            }
        }
        pending.retain(|p| !seen.contains(&p.id));
        events.extend(pending.into_iter().map(|p| p.event));
        Ok(events)
    }
}
