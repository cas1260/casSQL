use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

use cassql_core::{det, CasResult};
use cassql_crypto::Aes256GcmCipher;
use openraft::storage::{IOFlushed, RaftLogStorage};
use openraft::{LogState, RaftLogReader};
use openraft::vote::RaftLeaderId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::state::{StateMachine, STATE_FILE};
use crate::{storage_error, Entry, LogId, Types, Vote, AEAD_OVERHEAD, MAX_ENTRY_FRAME};

const BOOTSTRAP_FILE: &str = "bootstrap.raft";
const BOOTSTRAP_AAD: &[u8] = b"casSQL raft bootstrap v1";
const IDENTITY_BOOTSTRAP_AAD: &[u8] = b"casSQL raft bootstrap identidade v2";
const SQL_V4_BOOTSTRAP_AAD: &[u8] = b"casSQL raft bootstrap SQL V4";
const HARD_STATE_FILE: &str = "hard.raft";
const HARD_STATE_AAD: &[u8] = b"casSQL raft vote/commit v1";
const LOG_FILE: &str = "log.raft";
const LOG_ALTERNATE_FILE: &str = "log-alt.raft";
const LOCK_FILE: &str = "node.lock";
const HEADER_LEN: u64 = 8;

#[derive(Serialize, Deserialize)]
struct Bootstrap {
    node_id: u64,
    ready: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    identity_revision: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sql_v4: bool,
}

pub(crate) struct DirectoryLock {
    pub(crate) path: PathBuf,
    pub(crate) snapshots: Mutex<Option<uuid::Uuid>>,
    synced_bytes: Arc<AtomicU64>,
    _lock: File,
    _release: Release,
}

struct Release(Option<oneshot::Sender<()>>);

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl DirectoryLock {
    pub(crate) fn open(dir: &Path, release: oneshot::Sender<()>) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = fs::canonicalize(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.join(LOCK_FILE))?;
        lock_directory(&lock)?;
        Ok(Self { path, snapshots: Mutex::default(), synced_bytes: Arc::default(), _lock: lock, _release: Release(Some(release)) })
    }

    pub(crate) fn verify_shutdown(path: &Path, cipher: &Aes256GcmCipher) -> CasResult<()> {
        let lock = OpenOptions::new().read(true).write(true).open(path.join(LOCK_FILE)).map_err(storage_error)?;
        lock_directory(&lock).map_err(storage_error)?;
        let hard_state: HardState = read_metadata(&path.join(HARD_STATE_FILE), cipher, HARD_STATE_AAD)
            .map_err(storage_error)?;
        StateMachine::verify_shutdown(path, cipher, hard_state.committed)
    }

    pub(crate) fn verify_reopen(path: &Path, node_id: u64, cipher: &Aes256GcmCipher) -> CasResult<()> {
        let marker = read_bootstrap(&path.join(BOOTSTRAP_FILE), cipher).map_err(storage_error)?;
        marker.verify_node(node_id).map_err(storage_error)?;
        if !marker.ready && !marker.identity_revision && !marker.sql_v4 {
            return Err(storage_error(invalid("bootstrap Raft ainda não concluído")));
        }
        Ok(())
    }

    pub(crate) fn bootstrap(&self, node_id: u64, cipher: &Aes256GcmCipher) -> io::Result<()> {
        let marker_path = self.path.join(BOOTSTRAP_FILE);
        match read_bootstrap(&marker_path, cipher) {
            Ok(marker) => {
                marker.verify_node(node_id)?;
                if marker.ready || marker.identity_revision || marker.sql_v4 {
                    return Ok(());
                }
                // O Raft só inicia após `ready`; um log não vazio não pertence a esse bootstrap.
                match fs::metadata(self.path.join(LOG_FILE)) {
                    Ok(metadata) if metadata.len() > 0 => {
                        return Err(invalid("bootstrap Raft incompleto com log ativo; nó precisa de ressincronização"));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for name in [HARD_STATE_FILE, STATE_FILE, LOG_FILE, LOG_ALTERNATE_FILE] {
                    if self.path.join(name).try_exists()? {
                        // Diretório anterior ao marcador: os três arquivos continuam obrigatórios.
                        return Ok(());
                    }
                }
                write_metadata(&marker_path, cipher, BOOTSTRAP_AAD, &Bootstrap { node_id, ready: false, identity_revision: false, sql_v4: false })?;
            }
            Err(error) => return Err(error),
        }

        let hard_state = HardState { synced_len: Some(0), ..HardState::default() };
        write_metadata(&self.path.join(HARD_STATE_FILE), cipher, HARD_STATE_AAD, &hard_state)?;
        StateMachine::initialize(self, cipher)?;
        write_atomic(&self.path.join(LOG_FILE), &[])?;
        write_metadata(&marker_path, cipher, BOOTSTRAP_AAD, &Bootstrap { node_id, ready: true, identity_revision: false, sql_v4: false })
    }
}

/// A 0.2.6 não lê o marcador da nova revisão, mesmo depois da compactação do log.
pub(crate) fn require_identity_revision(dir: &Path, cipher: &Aes256GcmCipher) -> io::Result<()> {
    let path = dir.join(BOOTSTRAP_FILE);
    let mut marker = read_bootstrap(&path, cipher)?;
    if !marker.identity_revision {
        marker.ready = false;
        marker.identity_revision = true;
        write_metadata(&path, cipher, if marker.sql_v4 { SQL_V4_BOOTSTRAP_AAD } else { IDENTITY_BOOTSTRAP_AAD }, &marker)?;
    }
    Ok(())
}

pub(crate) fn require_sql_v4_revision(dir: &Path, cipher: &Aes256GcmCipher) -> io::Result<()> {
    let path = dir.join(BOOTSTRAP_FILE);
    let mut marker = read_bootstrap(&path, cipher)?;
    if !marker.sql_v4 {
        marker.ready = false;
        marker.sql_v4 = true;
        write_metadata(&path, cipher, SQL_V4_BOOTSTRAP_AAD, &marker)?;
    }
    Ok(())
}

fn read_bootstrap(path: &Path, cipher: &Aes256GcmCipher) -> io::Result<Bootstrap> {
    match read_metadata::<Bootstrap>(path, cipher, SQL_V4_BOOTSTRAP_AAD) {
        Ok(marker) if marker.sql_v4 && !marker.ready => return Ok(marker),
        Ok(_) => return Err(invalid("marcador SQL Raft V4 inválido")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }
    match read_metadata::<Bootstrap>(path, cipher, IDENTITY_BOOTSTRAP_AAD) {
        Ok(marker) if marker.identity_revision && !marker.ready && !marker.sql_v4 => Ok(marker),
        Ok(_) => Err(invalid("marcador de identidade Raft inválido")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(error),
        Err(_) => read_metadata::<Bootstrap>(path, cipher, BOOTSTRAP_AAD).and_then(|marker| {
            if marker.identity_revision || marker.sql_v4 { Err(invalid("marcador de revisão Raft inválido")) } else { Ok(marker) }
        }),
    }
}

impl Bootstrap {
    fn verify_node(&self, node_id: u64) -> io::Result<()> {
        if self.node_id != node_id {
            return Err(invalid("diretório Raft pertence a outro nó"));
        }
        Ok(())
    }
}

fn lock_directory(lock: &File) -> io::Result<()> {
    // No Unix, um processo filho recém-criado (como o `df`) segura a trava herdada até o exec: espere um pouco antes de recusar.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while let Err(error) = lock.try_lock() {
        if !matches!(error, fs::TryLockError::WouldBlock) || std::time::Instant::now() >= deadline {
            return Err(io::Error::other("diretório Raft já está em uso ou não pode ser bloqueado"));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) fn encode(data: &impl Serialize) -> io::Result<Vec<u8>> {
    serde_json::to_vec(data).map_err(|_| invalid("falha ao codificar dados Raft"))
}

pub(crate) fn decode<T: DeserializeOwned>(data: &[u8]) -> io::Result<T> {
    serde_json::from_slice(data).map_err(|_| invalid("dados Raft inválidos"))
}

pub(crate) fn encrypt(cipher: &Aes256GcmCipher, data: &[u8], aad: &[u8]) -> io::Result<Vec<u8>> {
    // Nonces do Raft usam o gerador do SO, inclusive quando o motor define uma semente.
    det::enter(None, || cipher.encrypt(data, Some(aad))).map_err(io::Error::other)
}

pub(crate) fn decrypt(cipher: &Aes256GcmCipher, data: &[u8], aad: &[u8]) -> io::Result<Vec<u8>> {
    cipher.decrypt(data, Some(aad)).map_err(|_| {
        io::Error::new(io::ErrorKind::PermissionDenied, "falha de autenticação dos dados Raft")
    })
}

fn missing_file(name: &str, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        return io::Error::new(error.kind(), format!("arquivo Raft {name} ausente; nó precisa de ressincronização"));
    }
    error
}

pub(crate) fn read_metadata<T: DeserializeOwned>(
    path: &Path,
    cipher: &Aes256GcmCipher,
    aad: &[u8],
) -> io::Result<T> {
    let bytes = fs::read(path).map_err(|error| {
        missing_file(&path.file_name().unwrap_or_default().to_string_lossy(), error)
    })?;
    decode(&decrypt(cipher, &bytes, aad)?)
}

pub(crate) fn write_metadata(
    path: &Path,
    cipher: &Aes256GcmCipher,
    aad: &[u8],
    data: &impl Serialize,
) -> io::Result<()> {
    let encrypted = encrypt(cipher, &encode(data)?, aad)?;
    write_atomic(path, &encrypted)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = File::create(&tmp).map_err(|error| atomic_error(path, "criar temporário", error))?;
        file.write_all(bytes).map_err(|error| atomic_error(path, "gravar temporário", error))?;
        file.sync_all().map_err(|error| atomic_error(path, "sincronizar temporário", error))?;
    }
    replace_file(&tmp, path).map_err(|error| atomic_error(path, "substituir arquivo", error))
}

fn atomic_error(path: &Path, operation: &str, error: io::Error) -> io::Error {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    io::Error::new(error.kind(), format!("{operation} {name}: {error}"))
}

#[cfg(unix)]
pub(crate) fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)?;
    let parent = dst.parent().ok_or_else(|| invalid("arquivo Raft sem diretório"))?;
    File::open(parent)?.sync_all()
}

#[cfg(windows)]
pub(crate) fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    const REPLACE_EXISTING: u32 = 1;
    const WRITE_THROUGH: u32 = 8;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (src, dst) = (wide(src), wide(dst));
    let mut delays = [5, 10, 20, 40, 80].into_iter();
    loop {
        // SAFETY: os buffers UTF-16 terminados em zero vivem durante a chamada síncrona.
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), REPLACE_EXISTING | WRITE_THROUGH) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // Um handle sem compartilhamento de remoção pode impedir a troca no Windows.
        if !matches!(error.raw_os_error(), Some(5 | 32)) {
            return Err(error);
        }
        let Some(delay) = delays.next() else { return Err(error) };
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct HardState {
    vote: Option<Vote>,
    committed: Option<LogId>,
    #[serde(default)]
    synced_len: Option<u64>,
    #[serde(default)]
    alternate_log: bool,
}

impl HardState {
    fn log_name(&self) -> &'static str {
        if self.alternate_log { LOG_ALTERNATE_FILE } else { LOG_FILE }
    }
}

#[derive(Serialize, Deserialize)]
enum Record {
    Entry(Box<Entry>),
    Truncate(Option<LogId>),
    Purge(LogId),
}

pub(crate) fn check_sql_v4_entry_size(payload: crate::Payload, epoch: crate::LeaderEpoch) -> CasResult<crate::Payload> {
    use std::io::Write;
    // O índice ainda será atribuído pelo core. Use o maior u64 para reservar todos os seus dígitos.
    let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
    let entry = Entry { log_id: LogId::new(leader, u64::MAX), payload: openraft::EntryPayload::Normal(payload) };
    let record = Record::Entry(Box::new(entry));
    struct Budget(usize);
    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| invalid("entrada V4 excedeu o limite"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let budget = crate::MAX_SQL_V4_ENTRY_BYTES - AEAD_OVERHEAD - HEADER_LEN as usize;
    serde_json::to_writer(Budget(budget), &record).map_err(|_| cassql_core::CasError::RaftV4TooLarge)?;
    let Record::Entry(entry) = record else { unreachable!() };
    let openraft::EntryPayload::Normal(payload) = entry.payload else { unreachable!() };
    Ok(payload)
}

struct Location {
    id: LogId,
    offset: u64,
    len: usize,
}

struct LogDisk {
    file: File,
    directory: Arc<DirectoryLock>,
    cipher: Arc<Aes256GcmCipher>,
    hard_state: HardState,
    end: u64,
    entries: BTreeMap<u64, Location>,
    purged: Option<LogId>,
}

impl LogDisk {
    fn last_log_id(&self) -> Option<LogId> {
        self.entries.last_key_value().map(|(_, location)| location.id).or(self.purged)
    }

    fn verify_entry(&self, id: LogId) -> io::Result<()> {
        let next_index = self.last_log_id().map_or(Some(0), |last| last.index.checked_add(1));
        if next_index != Some(id.index) {
            return Err(invalid("entrada Raft fora da sequência do log"));
        }
        Ok(())
    }

    fn record(&mut self, record: Record, offset: u64, len: usize) -> io::Result<()> {
        match record {
            Record::Entry(entry) => {
                let id = entry.log_id;
                self.verify_entry(id)?;
                self.entries.insert(id.index, Location { id, offset, len });
            }
            Record::Truncate(last) => {
                self.entries.retain(|index, _| last.is_some_and(|last| *index <= last.index));
            }
            Record::Purge(through) => {
                self.entries.retain(|index, _| *index > through.index);
                self.purged = Some(through);
            }
        }
        Ok(())
    }

    fn write_record(&mut self, record: Record) -> io::Result<()> {
        let encrypted = encrypt(&self.cipher, &encode(&record)?, &log_aad(self.end))?;
        let len = encrypted.len();
        if len > MAX_ENTRY_FRAME {
            return Err(invalid("frame do log Raft excede o limite"));
        }
        let offset = self.end;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&(len as u32).to_le_bytes())?;
        self.file.write_all(&crc32fast::hash(&encrypted).to_le_bytes())?;
        self.file.write_all(&encrypted)?;
        self.record(record, offset, len)?;
        self.end += HEADER_LEN + len as u64;
        Ok(())
    }

    fn truncate_after(&mut self, last: Option<LogId>) -> io::Result<()> {
        if self.last_log_id() == last {
            return Ok(());
        }
        // O journal preserva os frames anteriores; o índice remove o sufixo imediatamente.
        self.write_record(Record::Truncate(last))?;
        self.sync_records()
    }

    fn purge(&mut self, through: LogId) -> io::Result<()> {
        if self.purged.is_some_and(|last| last == through || last.index > through.index) {
            return Ok(());
        }
        let snapshot = StateMachine::verified_snapshot_boundary(&self.directory, &self.cipher)?;
        if !covers(snapshot, through) {
            return Err(invalid("purga Raft sem snapshot durável que cubra o prefixo"));
        }
        if self.entries.get(&through.index).map(|entry| entry.id) != Some(through)
            && snapshot != Some(through)
        {
            return Err(invalid("fronteira da purga Raft diverge do log"));
        }

        let next = HardState { alternate_log: !self.hard_state.alternate_log, ..self.hard_state };
        let path = self.directory.path.join(next.log_name());
        let tmp = path.with_extension("stage");
        let mut compacted = Self {
            file: OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&tmp)?,
            directory: self.directory.clone(), cipher: self.cipher.clone(), hard_state: next,
            end: 0, entries: BTreeMap::new(), purged: None,
        };
        compacted.write_record(Record::Purge(through))?;
        let offsets: Vec<_> = self.entries.range((Bound::Excluded(through.index), Bound::Unbounded))
            .map(|(_, location)| location.offset).collect();
        for offset in offsets {
            let Some((record @ Record::Entry(_), _)) = self.read_record(offset, self.end)? else {
                return Err(invalid("sufixo ilegível durante compactação Raft"));
            };
            compacted.write_record(record)?;
        }
        compacted.file.sync_all()?;
        replace_file(&tmp, &path)?;
        // Voto, commit e tamanho selecionam a geração em uma única substituição durável.
        // Se a troca do seletor tiver resultado incerto, as duas gerações são preservadas.
        compacted.save_hard_state(HardState { synced_len: Some(compacted.end), ..next })?;
        let retired = std::mem::replace(self, compacted);
        if let Err(error) = retired.file.set_len(0).and_then(|()| retired.file.sync_all()) {
            tracing::warn!(%error, "espaço da geração Raft anterior não liberado");
        }
        tracing::info!(before = retired.end, after = self.end, through = through.index, "log Raft compactado");
        Ok(())
    }

    fn sync_records(&mut self) -> io::Result<()> {
        self.file.sync_all()?;
        if Some(self.end) != self.hard_state.synced_len {
            self.save_hard_state(HardState { synced_len: Some(self.end), ..self.hard_state })?;
        }
        Ok(())
    }

    fn contains_log_id(&self, id: LogId) -> bool {
        self.entries.get(&id.index).is_some_and(|entry| entry.id == id) || self.purged == Some(id)
    }

    fn resume_snapshot_purge(&mut self, applied: LogId, file_len: u64) -> io::Result<()> {
        let leader = applied.committed_leader_id();
        // Apenas instalação adiante da geração selecionada. Um conflito no mesmo slot,
        // uma lacuna no sufixo ou a perda de frames sincronizados nunca entram aqui.
        if self.end != file_len || self.hard_state.synced_len != Some(self.end)
            || self.last_log_id().is_some_and(|last| last.index >= applied.index || last.committed_leader_id() > leader)
            || self.hard_state.committed.is_some_and(|commit| {
                commit.index >= applied.index || commit.committed_leader_id() > leader
                    || self.purged.is_some_and(|purged| {
                        commit.index < purged.index && commit.committed_leader_id() > purged.committed_leader_id()
                    })
            })
            || !self.hard_state.vote.is_some_and(|vote| {
                let voted = vote.leader_id().to_committed();
                voted > *leader || (voted == *leader && vote.is_committed())
            })
        {
            return Err(invalid("o log Raft perdeu uma entrada aplicada; nó precisa de ressincronização"));
        }
        StateMachine::verify_installed_snapshot(&self.directory, &self.cipher, applied)?;
        self.purge(applied)
    }

    fn read_record(&mut self, offset: u64, file_len: u64) -> io::Result<Option<(Record, usize)>> {
        if file_len - offset < HEADER_LEN {
            return Ok(None);
        }
        self.file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; 4];
        self.file.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header) as usize;
        self.file.read_exact(&mut header)?;
        let checksum = u32::from_le_bytes(header);
        if !(AEAD_OVERHEAD..=MAX_ENTRY_FRAME).contains(&len) {
            return Err(invalid("tamanho inválido no frame do log Raft"));
        }
        if file_len - offset - HEADER_LEN < len as u64 {
            return Ok(None);
        }
        let mut encrypted = vec![0; len];
        self.file.read_exact(&mut encrypted)?;
        if crc32fast::hash(&encrypted) != checksum {
            return Err(invalid("CRC inválido no frame completo do log Raft"));
        }
        // CRC válido com falha de autenticação: preserve o arquivo, inclusive com chave incorreta.
        let plain = decrypt(&self.cipher, &encrypted, &log_aad(offset))?;
        Ok(Some((decode(&plain)?, len)))
    }

    fn read_entries<R: RangeBounds<u64>>(&mut self, range: R, limit_bytes: bool) -> io::Result<Vec<Entry>> {
        let start = match range.start_bound() {
            Bound::Unbounded => Some(0),
            Bound::Included(&start) => Some(start),
            Bound::Excluded(start) => start.checked_add(1),
        };
        let end = match range.end_bound() {
            Bound::Unbounded => Some(u64::MAX),
            Bound::Included(&end) => Some(end),
            Bound::Excluded(end) => end.checked_sub(1),
        };
        let (Some(start), Some(end)) = (start, end) else { return Ok(Vec::new()); };
        if start > end {
            return Ok(Vec::new());
        }
        let mut bytes = 0;
        let mut offsets = Vec::new();
        for (_, location) in self.entries.range(start..=end) {
            bytes += location.len;
            if limit_bytes && bytes > MAX_ENTRY_FRAME {
                break;
            }
            offsets.push(location.offset);
        }
        offsets.into_iter().map(|offset| {
            match self.read_record(offset, self.end)? {
                Some((Record::Entry(entry), _)) => Ok(*entry),
                _ => Err(invalid("entrada Raft ilegível")),
            }
        }).collect()
    }

    fn save_hard_state(&mut self, next: HardState) -> io::Result<()> {
        write_metadata(&self.directory.path.join(HARD_STATE_FILE), &self.cipher, HARD_STATE_AAD, &next)?;
        self.hard_state = next;
        self.directory.synced_bytes.store(next.synced_len.unwrap_or(0), Ordering::Relaxed);
        Ok(())
    }
}

fn log_aad(offset: u64) -> [u8; 26] {
    let mut aad = *b"casSQL raft log v1\0\0\0\0\0\0\0\0";
    aad[18..].copy_from_slice(&offset.to_le_bytes());
    aad
}

pub(crate) fn covers(boundary: Option<LogId>, id: LogId) -> bool {
    boundary.is_some_and(|last| last.index > id.index || last == id)
}

#[derive(Clone)]
pub(crate) struct LogStore(Arc<Mutex<LogDisk>>);

impl LogStore {
    pub(crate) fn seed(directory: Arc<DirectoryLock>, cipher: Arc<Aes256GcmCipher>, vote: Vote, boundary: LogId) -> io::Result<()> {
        let hard_state = HardState { vote: Some(vote), synced_len: Some(0), ..HardState::default() };
        write_metadata(&directory.path.join(HARD_STATE_FILE), &cipher, HARD_STATE_AAD, &hard_state)?;
        // A mesma verificação e purga usadas ao retomar a instalação de uma imagem.
        Self::open(directory, cipher, Some(boundary)).map(|_| ())
    }

    pub(crate) fn open(
        directory: Arc<DirectoryLock>,
        cipher: Arc<Aes256GcmCipher>,
        applied: Option<LogId>,
    ) -> io::Result<(Self, bool)> {
        Self::open_log(directory, cipher, applied, false)
    }

    pub(crate) fn open_for_recovery(
        directory: Arc<DirectoryLock>, cipher: Arc<Aes256GcmCipher>, applied: LogId,
    ) -> io::Result<Self> {
        Self::open_log(directory, cipher, Some(applied), true).map(|(log, _)| log)
    }

    fn open_log(
        directory: Arc<DirectoryLock>, cipher: Arc<Aes256GcmCipher>, applied: Option<LogId>, strict: bool,
    ) -> io::Result<(Self, bool)> {
        let hard_state: HardState = read_metadata(&directory.path.join(HARD_STATE_FILE), &cipher, HARD_STATE_AAD)?;
        let name = hard_state.log_name();
        let file = OpenOptions::new().read(true).write(true).open(directory.path.join(name))
            .map_err(|error| missing_file(name, error))?;
        let mut file_len = file.metadata()?.len();
        // O que passou do último fsync nunca foi confirmado a ninguém e pode estar pela metade. A leitura para antes dele, e o
        // corte só vem depois de conferir todo o resto: um log recusado aqui fica como estava.
        let tail = hard_state.synced_len.filter(|synced| *synced < file_len);
        if let Some(synced) = tail { file_len = synced; }
        let mut disk = LogDisk {
            file,
            directory,
            cipher,
            hard_state,
            end: 0,
            entries: BTreeMap::new(),
            purged: None,
        };
        while let Some((record, len)) = disk.read_record(disk.end, file_len)? {
            disk.record(record, disk.end, len)?;
            disk.end += HEADER_LEN + len as u64;
        }
        // Um frame incompleto na região já confirmada ao Raft indica perda ou corrupção.
        if disk.hard_state.synced_len.is_some_and(|synced| disk.end < synced) {
            return Err(invalid("log Raft incompleto na região sincronizada; nó precisa de ressincronização"));
        }
        if strict && (disk.end != file_len || disk.hard_state.synced_len != Some(disk.end)) {
            return Err(invalid("recuperação Raft exige uma geração de log integralmente sincronizada"));
        }
        if strict {
            let mut previous = disk.purged;
            for location in disk.entries.values() {
                let index = previous.map_or(Some(0), |id| id.index.checked_add(1));
                if index != Some(location.id.index)
                    || previous.is_some_and(|id| id.committed_leader_id() > location.id.committed_leader_id())
                {
                    return Err(invalid("geração selecionada fora de ordem na recuperação Raft"));
                }
                previous = Some(location.id);
            }
        }
        if let Some(purged) = disk.purged {
            let snapshot = StateMachine::verified_snapshot_boundary(&disk.directory, &disk.cipher)?;
            if !covers(snapshot, purged) || !covers(applied, purged) {
                return Err(invalid("prefixo compactado sem snapshot ou estado aplicado correspondente"));
            }
        }
        if disk.hard_state.committed.is_some_and(|id| {
            !disk.purged.is_some_and(|purged| id.index < purged.index) && !disk.contains_log_id(id)
        }) {
            return Err(invalid("o log Raft perdeu uma entrada confirmada; nó precisa de ressincronização"));
        }
        // O nó morreu entre publicar o snapshot recebido e trocar o log. A troca só é retomada se imagem, estado, voto e log
        // conferem, e nada é gravado antes disso; qualquer outra falta da entrada aplicada continua recusada.
        if let Some(applied) = applied.filter(|id| !disk.contains_log_id(*id)) {
            disk.resume_snapshot_purge(applied, file_len)?;
            return Ok((Self(Arc::new(Mutex::new(disk))), false));
        }
        if let Some(synced) = tail {
            let bytes = disk.file.metadata()?.len() - synced;
            disk.file.set_len(synced)?;
            disk.file.sync_all()?;
            tracing::warn!(bytes, "cauda do log Raft sem fsync descartada");
        }
        if disk.end != file_len {
            if disk.hard_state.synced_len.is_none() {
                // Sem essa marca, o sufixo pode conter uma entrada já confirmada ao líder.
                return Err(invalid("log Raft antigo incompleto sem limite sincronizado; nó precisa de ressincronização"));
            }
            disk.file.set_len(disk.end)?;
            disk.sync_records()?;
            tracing::warn!(bytes = file_len - disk.end, "cauda incompleta do log Raft removida");
        } else if Some(disk.end) != disk.hard_state.synced_len {
            disk.sync_records()?;
        }
        let pristine = disk.last_log_id().is_none() && disk.hard_state.vote.is_none();
        disk.directory.synced_bytes.store(disk.end, Ordering::Relaxed);
        Ok((Self(Arc::new(Mutex::new(disk))), pristine))
    }

    pub(crate) fn replay_recovery(
        &self, snapshot: LogId, applied: LogId, applying: Option<u64>,
        mut apply: impl FnMut(Entry) -> io::Result<()>,
    ) -> io::Result<LogId> {
        let mut disk = self.0.lock().map_err(|_| io::Error::other("log Raft indisponível"))?;
        let committed = disk.hard_state.committed.unwrap_or(snapshot);
        let target = if covers(Some(committed), applied) { committed } else { applied };
        let vote = disk.hard_state.vote.ok_or_else(|| invalid("voto durável requerido para recuperação Raft"))?;
        if !disk.contains_log_id(snapshot) || !disk.contains_log_id(applied) || !disk.contains_log_id(target)
            || !covers(Some(applied), snapshot) || !covers(Some(target), committed)
            || committed.committed_leader_id() > target.committed_leader_id()
            || (!vote.is_committed() && target.committed_leader_id() == &vote.leader_id().to_committed())
            // Uma marca além da entrada seguinte é de versão anterior, que marcava a instalação de um snapshot: imagem e log
            // antigos ainda refazem o motor inteiro.
            || applying.is_some_and(|index| index <= applied.index || (index == applied.index + 1 && index > target.index))
            || disk.last_log_id().is_none_or(|last| last.committed_leader_id() > &vote.leader_id().to_committed())
        {
            return Err(invalid("snapshot, voto e sufixo confirmado não comprovam a recuperação Raft"));
        }
        let end = disk.end;
        let mut previous = snapshot;
        let mut index = snapshot.index;
        while index < target.index {
            index += 1;
            let location = disk.entries.get(&index).ok_or_else(|| invalid("lacuna no sufixo confirmado do Raft"))?;
            let offset = location.offset;
            let Some((Record::Entry(entry), _)) = disk.read_record(offset, end)? else {
                return Err(invalid("sufixo confirmado ilegível"));
            };
            if entry.log_id.index != index || entry.log_id.committed_leader_id() < previous.committed_leader_id() {
                return Err(invalid("sufixo confirmado fora de ordem"));
            }
            previous = entry.log_id;
            apply(*entry)?;
        }
        Ok(target)
    }

    pub(crate) fn synced_bytes(&self) -> Arc<AtomicU64> {
        self.0.lock().expect("log Raft indisponível na inicialização").directory.synced_bytes.clone()
    }

    async fn io<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut LogDisk) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let disk = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut disk = disk.lock().map_err(|_| io::Error::other("log Raft indisponível"))?;
            op(&mut disk)
        }).await.map_err(io::Error::other)?
    }
}

impl RaftLogReader<Types> for LogStore {
    async fn try_get_log_entries<R>(&mut self, range: R) -> io::Result<Vec<Entry>>
    where R: RangeBounds<u64> + Clone + Debug + Send {
        // Converta os limites emprestados antes de enviar a operação para spawn_blocking.
        let bounds = (range.start_bound().cloned(), range.end_bound().cloned());
        self.io(move |disk| disk.read_entries(bounds, false)).await
    }

    async fn limited_get_log_entries(&mut self, start: u64, end: u64) -> io::Result<Vec<Entry>> {
        self.io(move |disk| disk.read_entries(start..end, true)).await
    }

    async fn read_vote(&mut self) -> io::Result<Option<Vote>> {
        self.io(|disk| Ok(disk.hard_state.vote)).await
    }
}

impl RaftLogStorage<Types> for LogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> io::Result<LogState<Types>> {
        self.io(|disk| Ok(LogState {
            last_purged_log_id: disk.purged,
            last_log_id: disk.last_log_id(),
        })).await
    }

    async fn get_log_reader(&mut self) -> Self {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let vote = *vote;
        self.io(move |disk| disk.save_hard_state(HardState { vote: Some(vote), ..disk.hard_state })).await
    }

    async fn save_committed(&mut self, committed: Option<LogId>) -> io::Result<()> {
        self.io(move |disk| disk.save_hard_state(HardState { committed, ..disk.hard_state })).await
    }

    async fn read_committed(&mut self) -> io::Result<Option<LogId>> {
        self.io(|disk| Ok(disk.hard_state.committed)).await
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<Types>) -> io::Result<()>
    where I: IntoIterator<Item = Entry> + Send, I::IntoIter: Send {
        let entries: Vec<_> = entries.into_iter().collect();
        let result = self.io(move |disk| {
            for entry in entries {
                disk.verify_entry(entry.log_id)?;
                disk.write_record(Record::Entry(Box::new(entry)))?;
            }
            disk.sync_records()
        }).await;
        callback.io_completed(result.as_ref().copied().map_err(|error| io::Error::new(error.kind(), error.to_string())));
        result
    }

    async fn truncate_after(&mut self, last: Option<LogId>) -> io::Result<()> {
        self.io(move |disk| disk.truncate_after(last)).await
    }

    async fn purge(&mut self, through: LogId) -> io::Result<()> {
        self.io(move |disk| disk.purge(through)).await
    }
}

#[cfg(test)]
mod tests {
    use openraft::entry::RaftEntry;
    use openraft::vote::RaftLeaderId;

    use super::*;

    #[test]
    fn nonces_raft_nao_herdam_semente_do_motor() {
        let cipher = Aes256GcmCipher::generate();
        let seed = det::DetSeed::fresh();
        let seal = || det::scope(seed, || encrypt(&cipher, b"SELECT 1", HARD_STATE_AAD).unwrap());
        let first = seal();
        let second = seal();
        assert_ne!(first[..12], second[..12]);
        assert_eq!(decrypt(&cipher, &second, HARD_STATE_AAD).unwrap(), b"SELECT 1");
    }

    #[tokio::test]
    async fn truncamento_persiste_e_purga_sem_snapshot_falha() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let open = || {
            let (release, _) = oneshot::channel();
            let directory = DirectoryLock::open(&path, release).unwrap();
            directory.bootstrap(1, &cipher).unwrap();
            LogStore::open(Arc::new(directory), cipher.clone(), None).unwrap().0
        };
        let first = *Vote::new_committed(1, 1).leader_id();
        let second = *Vote::new_committed(2, 2).leader_id();
        let initial = (0..4).map(|index| Entry::new_blank(LogId::new(first.to_committed(), index)));
        let mut log = open();
        log.append(initial, IOFlushed::noop()).await.unwrap();
        let through = LogId::new(first.to_committed(), 1);
        log.truncate_after(Some(through)).await.unwrap();
        let last = LogId::new(second.to_committed(), 2);
        log.append([Entry::new_blank(last)], IOFlushed::noop()).await.unwrap();
        assert!(log.purge(through).await.is_err());
        drop(log);

        let mut log = open();
        let state = log.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id, None);
        assert_eq!(state.last_log_id, Some(last));
        let ids: Vec<_> = log.try_get_log_entries(..).await.unwrap().into_iter().map(|entry| entry.log_id).collect();
        assert_eq!(ids, vec![LogId::new(first.to_committed(), 0), through, last]);
        drop(log);
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn perda_em_frame_sincronizado_sem_commit_nao_e_reparada() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let (release, _) = oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&path, release).unwrap());
        directory.bootstrap(1, &cipher).unwrap();
        let (mut log, _) = LogStore::open(directory.clone(), cipher.clone(), None).unwrap();
        let leader = Vote::new_committed(1, 1).leader_id().to_committed();
        log.append([Entry::new_blank(LogId::new(leader, 0))], IOFlushed::noop()).await.unwrap();
        assert_eq!(log.read_committed().await.unwrap(), None);
        drop(log);

        let log_path = path.join(LOG_FILE);
        let file = OpenOptions::new().write(true).open(&log_path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        drop(file);
        let bytes = fs::read(&log_path).unwrap();
        assert!(matches!(LogStore::open(directory, cipher, None), Err(error) if error.to_string().contains("região sincronizada")));
        assert_eq!(fs::read(log_path).unwrap(), bytes);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn retoma_bootstrap_interrompido_sem_inicializar_metadados_de_no_ativo() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cipher = Aes256GcmCipher::generate();
        let (release, _) = oneshot::channel();
        let directory = DirectoryLock::open(&path, release).unwrap();
        let marker = path.join(BOOTSTRAP_FILE);
        write_metadata(&marker, &cipher, BOOTSTRAP_AAD, &Bootstrap { node_id: 1, ready: false, identity_revision: false, sql_v4: false }).unwrap();
        StateMachine::initialize(&directory, &cipher).unwrap();
        assert!(directory.bootstrap(2, &cipher).is_err());
        directory.bootstrap(1, &cipher).unwrap();
        assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).unwrap().ready);
        assert!(path.join(HARD_STATE_FILE).is_file());
        assert!(path.join(STATE_FILE).is_file());
        assert_eq!(fs::metadata(path.join(LOG_FILE)).unwrap().len(), 0);
        drop(directory);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn revisao_de_identidade_preserva_dados_e_impede_leitura_do_marcador_legado() {
        let path = std::env::temp_dir().join(format!("cassql-identidade-{}", uuid::Uuid::new_v4()));
        let cipher = Aes256GcmCipher::generate();
        let (release, _) = oneshot::channel();
        let directory = DirectoryLock::open(&path, release).unwrap();
        directory.bootstrap(1, &cipher).unwrap();
        let marker = path.join(BOOTSTRAP_FILE);
        assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).is_ok());
        let files = [HARD_STATE_FILE, STATE_FILE, LOG_FILE].map(|name| fs::read(path.join(name)).unwrap());

        require_identity_revision(&path, &cipher).unwrap();
        let revision = fs::read(&marker).unwrap();
        assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).is_err());
        require_identity_revision(&path, &cipher).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), revision);
        DirectoryLock::verify_reopen(&path, 1, &cipher).unwrap();
        assert!(DirectoryLock::verify_reopen(&path, 2, &cipher).is_err());
        directory.bootstrap(1, &cipher).unwrap();
        assert_eq!([HARD_STATE_FILE, STATE_FILE, LOG_FILE].map(|name| fs::read(path.join(name)).unwrap()), files);
        drop(directory);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn v4_e_revisao_de_identidade_sobrevivem_em_qualquer_ordem() {
        for identity_first in [true, false] {
            let path = std::env::temp_dir().join(format!("cassql_raft_v4_marker_{}", uuid::Uuid::new_v4()));
            let cipher = Aes256GcmCipher::generate();
            let (release, _) = tokio::sync::oneshot::channel();
            let directory = DirectoryLock::open(&path, release).unwrap();
            directory.bootstrap(1, &cipher).unwrap();
            let marker = path.join(BOOTSTRAP_FILE);
            assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).is_ok());
            if identity_first {
                require_identity_revision(&path, &cipher).unwrap();
                require_sql_v4_revision(&path, &cipher).unwrap();
            } else {
                require_sql_v4_revision(&path, &cipher).unwrap();
                assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).is_err());
                require_identity_revision(&path, &cipher).unwrap();
            }
            let stored = read_bootstrap(&marker, &cipher).unwrap();
            assert!(stored.identity_revision && stored.sql_v4);
            // Sem entrada SQL no log: a recusa antiga não depende de Enable ainda estar lá.
            assert!(fs::read(path.join(LOG_FILE)).unwrap().is_empty());
            assert!(read_metadata::<Bootstrap>(&marker, &cipher, BOOTSTRAP_AAD).is_err());
            let bytes = fs::read(&marker).unwrap();
            require_identity_revision(&path, &cipher).unwrap();
            require_sql_v4_revision(&path, &cipher).unwrap();
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            DirectoryLock::verify_reopen(&path, 1, &cipher).unwrap();
            drop(directory);
            fs::remove_dir_all(path).unwrap();
        }
    }
}
