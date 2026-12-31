use std::future::poll_fn;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use cassql_core::{CasError, CasResult};
use cassql_crypto::Aes256GcmCipher;
use futures_core::Stream;
use openraft::storage::{EntryResponder, RaftStateMachine};
use openraft::type_config::alias::{SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::{EntryPayload, RaftSnapshotBuilder, Snapshot, SnapshotMeta};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::disk::{covers, invalid, read_metadata, replace_file, write_metadata, DirectoryLock, LogStore};
use crate::{storage_error, Applier, Entry, LeaderEpoch, LogId, Payload, RecordedReplacement, SnapshotCapture, Types};
use crate::network::rotation::{self, IdentityPolicy, Rotations};

type PeerConfiguration = (StoredMembershipOf<Types>, Vec<RecordedReplacement>, Rotations);

const STATE_AAD: &[u8] = b"casSQL raft applied state v1";
pub(crate) const STATE_FILE: &str = "state.raft";
pub(crate) const SNAPSHOT_CHUNK: usize = 256 * 1024;
pub(crate) const LEGACY_SNAPSHOT_BYTES: u64 = 1 << 30;
pub const MAX_SNAPSHOT_BYTES: u64 = 1 << 40;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct SnapshotManifest {
    pub(crate) meta: SnapshotMetaOf<Types>,
    pub(crate) len: u64,
    pub(crate) digest: [u8; 32],
    pub(crate) format: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) sql_v3: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) replacements: Vec<RecordedReplacement>,
    #[serde(default, skip_serializing_if = "Rotations::is_empty")]
    pub(crate) rotations: Rotations,
    #[serde(default, skip_serializing_if = "ShardRecords::is_empty")]
    pub(crate) shard_records: ShardRecords,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sql_policy_index: Option<u64>,
}

impl SnapshotManifest {
    pub(crate) fn sql_v4(&self) -> bool { self.format == 3 }

    pub(crate) fn validate(&self) -> io::Result<LogId> {
        let last = self.meta.last_log_id.ok_or_else(|| invalid("snapshot Raft sem fronteira"))?;
        let format = if self.sql_v4() { 3 } else if self.rotations.is_empty() { 1 } else { 2 };
        if self.format != format || self.sql_v4() && !self.shard_records.is_empty()
            || self.sql_policy_index.is_some_and(|index| !self.sql_v4() || index > last.index)
            || self.len == 0 || self.len > MAX_SNAPSHOT_BYTES || self.replacements.len() > MAX_REPLACEMENTS
            || self.rotations.len() > self.replacements.len()
            || !rotation::validate_manifest(&self.rotations, &self.replacements, last.index)
            || self.shard_records.len() > MAX_SHARD_RECORDS
            || self.shard_records.iter().any(|(id, record)| id.is_nil() || !valid_shard_record(record))
            || !self.meta.last_membership.log_id().is_some_and(|member| {
                covers(Some(last), member) && member.committed_leader_id() <= last.committed_leader_id()
            })
        {
            return Err(invalid("manifesto de snapshot Raft inválido"));
        }
        Ok(last)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct PublishedSnapshot {
    generation: Uuid,
    manifest: SnapshotManifest,
}

/// Handle da imagem imutável. Recepção e captura usam arquivos temporários de nome local.
pub(crate) struct SnapshotFile {
    pub(crate) file: File,
    path: PathBuf,
    temporary: bool,
    pub(crate) manifest: Option<SnapshotManifest>,
    pub(crate) prepared: Option<Box<dyn crate::PreparedSnapshot>>,
    // A instalação pode continuar no core depois que a sessão de rede for cancelada.
    pub(crate) receipt_slot: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl SnapshotFile {
    pub(crate) fn stage(dir: &Path) -> io::Result<Self> {
        let path = dir.join(format!("snapshot-{}.stage", Uuid::new_v4()));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&path)?;
        Ok(Self { file, path, temporary: true, manifest: None, prepared: None, receipt_slot: None })
    }

    pub(crate) fn resume(dir: &Path, identity: [u8; 32], len: u64, check_space: impl FnOnce(u64) -> io::Result<()>) -> io::Result<(Self, u64)> {
        let name = format!("snapshot-{}.part", identity.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
        let path = dir.join(&name);
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let other = entry.file_name();
            let obsolete = other != *name && other.to_str().and_then(|name| name.strip_prefix("snapshot-")?.strip_suffix(".part"))
                .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
            if obsolete && entry.file_type()?.is_file() { std::fs::remove_file(entry.path())?; }
        }
        let received = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => return Err(invalid("arquivo de retomada Raft inválido")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        let offset = if received == len { len } else if received < len { received - received % SNAPSHOT_CHUNK as u64 } else { 0 };
        check_space(offset)?;
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&path)?;
        if received != offset { file.set_len(offset)?; }
        Ok((Self { file, path, temporary: false, manifest: None, prepared: None, receipt_slot: None }, offset))
    }

    pub(crate) fn discard_on_drop(&mut self) { self.temporary = true; }

    fn open(dir: &Path, published: &PublishedSnapshot) -> io::Result<Self> {
        let path = snapshot_path(dir, published.generation);
        Ok(Self { file: File::open(&path)?, path, temporary: false, manifest: Some(published.manifest.clone()), prepared: None, receipt_slot: None })
    }

    fn verify(&mut self) -> io::Result<SnapshotManifest> {
        let manifest = self.manifest.clone().ok_or_else(|| invalid("snapshot Raft sem manifesto"))?;
        manifest.validate()?;
        if self.file.metadata()?.len() != manifest.len || hash(&mut self.file, manifest.len)? != manifest.digest {
            return Err(invalid("imagem de snapshot Raft não confere com manifesto"));
        }
        Ok(manifest)
    }

    fn publish(&mut self, dir: &Path, manifest: SnapshotManifest) -> io::Result<PublishedSnapshot> {
        let generation = Uuid::new_v4();
        self.file.sync_all()?;
        self.publish_synced(dir, manifest, generation)
    }

    fn publish_synced(&mut self, dir: &Path, manifest: SnapshotManifest, generation: Uuid) -> io::Result<PublishedSnapshot> {
        replace_file(&self.path, &snapshot_path(dir, generation))?;
        self.temporary = false;
        Ok(PublishedSnapshot { generation, manifest })
    }
}

impl Drop for SnapshotFile {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn snapshot_path(dir: &Path, generation: Uuid) -> PathBuf {
    dir.join(format!("snapshot-{generation}.raft"))
}

fn remove_capture_stages(dir: &Path) -> io::Result<()> {
    // O estado só referencia snapshot-<uuid>.raft. .stage nunca é selecionado, e .part permite retomada.
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_stage = name.to_str().and_then(|name| name.strip_prefix("snapshot-")?.strip_suffix(".stage"))
            .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|uuid| uuid.to_string() == name));
        if !is_stage { continue; }
        let path = entry.path();
        let meta = path.symlink_metadata()?;
        if !meta.is_file() { continue; }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 { continue; }
        }
        if let Err(error) = std::fs::remove_file(&path) {
            tracing::warn!(%error, "Imagem temporária da captura Raft ainda retida");
        }
    }
    Ok(())
}

fn hash(file: &mut File, len: u64) -> io::Result<[u8; 32]> {
    file.rewind()?;
    let mut remaining = len;
    let mut buffer = vec![0; SNAPSHOT_CHUNK];
    let mut hash = Sha256::new();
    while remaining != 0 {
        let size = remaining.min(SNAPSHOT_CHUNK as u64) as usize;
        file.read_exact(&mut buffer[..size])?;
        hash.update(&buffer[..size]);
        remaining -= size as u64;
    }
    file.rewind()?;
    Ok(hash.finalize().into())
}

struct BoundedSnapshotWriter<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl Write for BoundedSnapshotWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining { return Err(invalid("snapshot Raft excede 1 TiB")); }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> { self.file.flush() }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Progress {
    last_applied: Option<LogId>,
    membership: StoredMembershipOf<Types>,
    applying: Option<u64>,
    #[serde(default)]
    snapshot: Option<PublishedSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<RecoveryCheckpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replacements: Vec<RecordedReplacement>,
    #[serde(default, skip_serializing_if = "Rotations::is_empty")]
    rotations: Rotations,
    #[serde(default, skip_serializing_if = "ShardRecords::is_empty")]
    shard_records: ShardRecords,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sql_v4: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sql_policy_index: Option<u64>,
}

fn is_sql_command(entry: &Entry) -> bool {
    match &entry.payload {
        EntryPayload::Normal(Payload::Sql(_) | Payload::SqlV2 { .. } | Payload::SqlV3 { .. }) => true,
        EntryPayload::Normal(Payload::SqlV4(record)) => matches!(record.sql_v4.body(), crate::SqlV4Body::Command { .. }),
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct RecoveryCheckpoint {
    boundary: LogId,
    proof: crate::RecoveryProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacements: Option<Vec<RecordedReplacement>>,
    #[serde(default, skip_serializing_if = "Rotations::is_empty")]
    rotations: Rotations,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sql_v4: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sql_policy_index: Option<u64>,
}

const MAX_REPLACEMENTS: usize = 1024;
const MAX_SHARD_RECORDS: usize = 2048;
const MAX_SHARD_SNAPSHOT_METADATA: usize = 512 * 1024;
const MAX_SHARD_PLAN_BYTES: usize = 32 * 1024;
pub(crate) type ShardRecords = std::collections::BTreeMap<Uuid, ShardRecord>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ShardDecision { Commit, Abort }

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShardRecord {
    pub coordinator: u64,
    pub participants: std::collections::BTreeSet<u64>,
    pub prepared: std::collections::BTreeSet<u64>,
    pub finalized: std::collections::BTreeSet<u64>,
    pub decision: Option<ShardDecision>,
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShardTransition {
    pub shard_transaction: Uuid,
    pub expected: Option<ShardRecord>,
    pub next: ShardRecord,
}

fn valid_shard_record(record: &ShardRecord) -> bool {
    record.coordinator != 0 && !record.participants.is_empty()
        && record.participants.len() <= 16 && !record.participants.contains(&0)
        && record.prepared.is_subset(&record.participants) && record.finalized.is_subset(&record.participants)
        && (record.decision != Some(ShardDecision::Commit) || record.prepared == record.participants)
        && (record.decision.is_some() || (record.finalized.is_empty() && !record.released))
        && (!record.released || record.finalized == record.participants)
        && match record.plan.as_deref() {
            None => record.released,
            Some(plan) => !record.released && !plan.is_empty() && plan.len() <= MAX_SHARD_PLAN_BYTES,
        }
}

fn apply_shard_transition(records: &mut ShardRecords, change: ShardTransition) {
    let ShardTransition { shard_transaction, expected, next } = change;
    if shard_transaction.is_nil() || !valid_shard_record(&next) { return; }
    let current = records.get(&shard_transaction);
    if current == Some(&next) || current != expected.as_ref() { return; }
    if let Some(current) = current {
        if current.coordinator != next.coordinator || current.participants != next.participants
            || !current.prepared.is_subset(&next.prepared) || !current.finalized.is_subset(&next.finalized)
            || (current.decision.is_some() && current.decision != next.decision)
            || (current.decision.is_some() && current.prepared != next.prepared)
            || (current.decision.is_none() && (!next.finalized.is_empty() || next.released))
            || (next.released && current.finalized != current.participants)
            || (!next.released && next.plan != current.plan)
            || current.released
        { return; }
    } else {
        if records.len() >= MAX_SHARD_RECORDS || !next.prepared.is_empty() || next.decision.is_some()
            || records.values().any(|record| !record.released) { return; }
        let mut largest = next.clone();
        largest.prepared = next.participants.clone();
        largest.finalized = next.participants.clone();
        largest.decision = Some(ShardDecision::Commit);
        let size = |record: &ShardRecord| serde_json::to_vec(record).map_or(usize::MAX, |bytes| bytes.len() + 48);
        if records.values().map(size).fold(size(&largest), usize::saturating_add) > MAX_SHARD_SNAPSHOT_METADATA {
            return;
        }
    }
    records.insert(shard_transaction, next);
}

fn record_replacement(
    replacements: &mut Vec<RecordedReplacement>, membership: &StoredMembershipOf<Types>, record: RecordedReplacement,
) {
    let intent = &record.replacement;
    let membership = membership.membership();
    if replacements.len() >= MAX_REPLACEMENTS || replacements.iter().map(|record| &record.replacement)
        .any(|existing| existing.request == intent.request || existing.retired_id == intent.new_id || existing.new_id == intent.new_id)
        || membership.get_joint_config().len() != 1
        || !membership.voter_ids().any(|id| id == intent.retired_id)
        || membership.nodes().any(|(&id, _)| id == intent.new_id)
        || replacements.last().is_some_and(|previous| membership.voter_ids().any(|id| id == previous.replacement.retired_id))
    {
        return;
    }
    replacements.push(record);
}

impl Progress {
    fn read(path: &Path, cipher: &Aes256GcmCipher) -> CasResult<Self> {
        let progress: Self = read_metadata(&path.join(STATE_FILE), cipher, STATE_AAD).map_err(storage_error)?;
        if let Some(index) = progress.applying {
            return Err(CasError::Storage(format!(
                "nó do cluster precisa de ressincronização: entrada {index} pode ter sido aplicada parcialmente"
            )));
        }
        Ok(progress)
    }
}

pub(crate) struct StateMachine {
    directory: Arc<DirectoryLock>,
    cipher: Arc<Aes256GcmCipher>,
    applier: Arc<dyn Applier>,
    identity_policy: Option<Arc<IdentityPolicy>>,
    progress: Progress,
    sql_v4: Arc<std::sync::atomic::AtomicBool>,
    sql_policy_index: Arc<std::sync::atomic::AtomicU64>,
    snapshot_publication_failed: bool,
}

impl StateMachine {
    pub(crate) fn sql_v4_status(&self) -> Arc<std::sync::atomic::AtomicBool> { self.sql_v4.clone() }
    pub(crate) fn sql_policy_status(&self) -> Arc<std::sync::atomic::AtomicU64> { self.sql_policy_index.clone() }

    pub(crate) fn recover(
        directory: Arc<DirectoryLock>, cipher: Arc<Aes256GcmCipher>, applier: Arc<dyn Applier>,
        members: &std::collections::BTreeMap<u64, openraft::BasicNode>, dynamic: bool,
    ) -> CasResult<(Self, LogStore)> {
        let result = (|| -> io::Result<_> {
            let path = directory.path.join(STATE_FILE);
            let mut progress: Progress = read_metadata(&path, &cipher, STATE_AAD)?;
            if progress.shard_records.values().any(|record| applier.shard_group() != Some(record.coordinator)) {
                return Err(invalid("metadados de shard incompatíveis com o motor local"));
            }
            if !dynamic && !progress.replacements.is_empty() {
                return Err(invalid("filiação reconfigurada exige manter transporte TLS por nó"));
            }
            let applied = progress.last_applied.ok_or_else(|| invalid("progresso aplicado ausente"))?;
            let published = progress.snapshot.as_ref().ok_or_else(|| invalid("recuperação exige snapshot Raft local publicado"))?;
            let mut image = SnapshotFile::open(&directory.path, published)?;
            let manifest = image.verify()?;
            if (manifest.sql_v4() || progress.sql_v4) && !applier.supports_sql_v4() {
                return Err(invalid("recuperação exige suporte ao SQL Raft V4"));
            }
            if manifest.shard_records.values().any(|record| applier.shard_group() != Some(record.coordinator)) {
                return Err(invalid("snapshot de shard incompatível com o motor local"));
            }
            let boundary = manifest.validate()?;
            let membership = manifest.meta.last_membership.membership();
            let config = membership.get_joint_config();
            if !applier.snapshots_enabled() || (!dynamic && (progress.membership != manifest.meta.last_membership
                || config.len() != 1 || !config[0].iter().eq(members.keys())
                || !membership.nodes().eq(members.iter())))
            {
                return Err(invalid("snapshot não corresponde aos membros fixos do Raft"));
            }
            let logs = LogStore::open_for_recovery(directory.clone(), cipher.clone(), applied)?;
            remove_capture_stages(&directory.path)?;
            // Revalida o sufixo antes de criar o candidato; nunca abre o heap original.
            let mut restored_membership = manifest.meta.last_membership.clone();
            let mut replacements = manifest.replacements.clone();
            let mut rotations = manifest.rotations.clone();
            let mut shard_records = manifest.shard_records.clone();
            if applied == boundary && (restored_membership != progress.membership || replacements != progress.replacements || rotations != progress.rotations
                || shard_records != progress.shard_records || manifest.sql_v4() != progress.sql_v4 || manifest.sql_policy_index != progress.sql_policy_index) {
                return Err(invalid("snapshot não corresponde à filiação aplicada"));
            }
            let target = logs.replay_recovery(boundary, applied, progress.applying, |entry| {
                match entry.payload {
                    EntryPayload::Membership(membership) if dynamic => {
                        restored_membership = StoredMembershipOf::<Types>::new(Some(entry.log_id), membership);
                    }
                    EntryPayload::Membership(_) => return Err(invalid("mudança de membros no sufixo de recuperação Raft")),
                    EntryPayload::Normal(Payload::Shard(change)) => {
                        if applier.shard_group() != Some(change.next.coordinator) { return Err(invalid("transição de shard fora do grupo coordenador")); }
                        apply_shard_transition(&mut shard_records, change);
                    }
                    _ => {}
                }
                if entry.log_id == applied && (restored_membership != progress.membership || shard_records != progress.shard_records) {
                    return Err(invalid("filiação não corresponde ao progresso aplicado"));
                }
                Ok(())
            })?;
            let epoch = |id: LogId| {
                let leader = id.committed_leader_id();
                LeaderEpoch { term: leader.term, node_id: leader.node_id }
            };
            let resumable = progress.recovery.as_ref().filter(|checkpoint| checkpoint.boundary == target);
            let resumed = if let Some(checkpoint) = resumable {
                if checkpoint.sql_v4 && !applier.supports_sql_v4() {
                    return Err(invalid("prova de recuperação com revisão SQL Raft incompatível"));
                }
                replacements = checkpoint.replacements.clone().unwrap_or_else(|| progress.replacements.clone());
                rotations.clone_from(&checkpoint.rotations);
                applier.resume_recovery(&checkpoint.proof, target.index, epoch(target))?
            } else { false };
            if let Some(checkpoint) = resumable.filter(|_| resumed) {
                progress.sql_v4 = checkpoint.sql_v4;
                progress.sql_policy_index = checkpoint.sql_policy_index;
                if progress.sql_v4 { crate::disk::require_sql_v4_revision(&directory.path, &cipher)?; }
                tracing::info!(index = target.index, "Retomada de geração SQL comprovada pelo checkpoint de recuperação");
            } else {
                replacements = manifest.replacements.clone();
                rotations = manifest.rotations.clone();
                let mut membership = manifest.meta.last_membership.clone();
                // A prova anterior ainda vale no disco. A próxima materialização pode precisar do espaço das órfãs.
                applier.mark_generations_on_open(progress.recovery.as_ref().map(|checkpoint| checkpoint.proof.generation));
                let mut candidate = applier.prepare_recovery(image.file.try_clone()?, epoch(boundary))?;
                let mut sql_v4 = manifest.sql_v4();
                let mut sql_policy_index = manifest.sql_policy_index;
                let id = logs.replay_recovery(boundary, applied, progress.applying, |entry| {
                    let index = entry.log_id.index;
                    let epoch = epoch(entry.log_id);
                    let command = is_sql_command(&entry);
                    match &entry.payload {
                        EntryPayload::Normal(Payload::Sql(payload)) => candidate.apply(index, epoch, Some(payload)),
                        EntryPayload::Normal(Payload::SqlV2 { sql_v2 }) => candidate.apply_sql_v2(index, epoch, sql_v2)?,
                        EntryPayload::Normal(Payload::SqlV3 { sql_v3 }) => candidate.apply_sql_v3(index, epoch, sql_v3)?,
                        EntryPayload::Normal(Payload::SqlV4(record)) => {
                            if !applier.supports_sql_v4() { return Err(invalid("recuperação exige suporte ao SQL Raft V4")); }
                            let entry = &record.sql_v4;
                            entry.validate(epoch)?;
                            match entry.body() {
                                crate::SqlV4Body::Enable { operator } => {
                                    candidate.apply(index, epoch, None);
                                    if !sql_v4 && candidate.authorize_replacement(operator) {
                                        sql_v4 = true;
                                        sql_policy_index = Some(index);
                                    }
                                }
                                crate::SqlV4Body::Bootstrap => {
                                    candidate.apply(index, epoch, None);
                                    if !sql_v4 { sql_policy_index = Some(index); sql_v4 = true; }
                                }
                                _ if sql_v4 => candidate.apply_sql_v4(index, entry, sql_policy_index.unwrap_or(0))?,
                                _ => return Err(invalid("entrada SQL Raft V4 anterior à ativação")),
                            }
                        }
                        _ => candidate.apply(index, epoch, None),
                    }
                    match entry.payload {
                        EntryPayload::Membership(config) => membership = StoredMembershipOf::<Types>::new(Some(entry.log_id), config),
                        EntryPayload::Normal(Payload::ReplaceNode(record)) if candidate.authorize_replacement(&record.operator) => {
                            record_replacement(&mut replacements, &membership, record);
                        }
                        EntryPayload::Normal(Payload::RotateLeaf(record)) if candidate.authorize_replacement(&record.operator) => {
                            rotation::apply(&mut rotations, &replacements, &membership, record.rotation, index);
                        }
                        _ => {}
                    }
                    if command && sql_v4 { sql_policy_index = Some(index); }
                    if entry.log_id == applied && (replacements != progress.replacements || rotations != progress.rotations || sql_v4 != progress.sql_v4
                        || progress.sql_policy_index.is_some() && sql_policy_index != progress.sql_policy_index) {
                        return Err(invalid("identidade ou revisão SQL diverge do progresso aplicado"));
                    }
                    Ok(())
                })?;
                if sql_v4 { crate::disk::require_sql_v4_revision(&directory.path, &cipher)?; }
                progress.recovery = candidate.checkpoint()?.map(|proof| RecoveryCheckpoint {
                    boundary: id, proof, replacements: dynamic.then(|| replacements.clone()), rotations: rotations.clone(), sql_v4,
                    sql_policy_index,
                });
                if !rotations.is_empty() { crate::disk::require_identity_revision(&directory.path, &cipher)?; }
                if let Some(checkpoint) = &progress.recovery {
                    if let Err(error) = write_metadata(&path, &cipher, STATE_AAD, &progress) {
                        // Se a substituição ficou visível (ou não pode ser verificada),
                        // o registro pode ainda referenciar o candidato.
                        if !matches!(read_metadata::<Progress>(&path, &cipher, STATE_AAD),
                            Ok(stored) if stored.recovery.as_ref() != Some(checkpoint))
                        {
                            candidate.preserve_checkpoint();
                        }
                        return Err(error);
                    }
                    candidate.preserve_checkpoint();
                } else {
                    // Não deixar uma prova antiga disponível ao publicar undo em memória.
                    write_metadata(&path, &cipher, STATE_AAD, &progress)?;
                }
                candidate.publish(id.index, epoch(id))?;
                progress.sql_v4 = sql_v4;
                progress.sql_policy_index = sql_policy_index;
            }
            progress.last_applied = Some(target);
            progress.membership = restored_membership;
            progress.replacements = replacements;
            progress.rotations = rotations;
            progress.shard_records = shard_records;
            progress.applying = None;
            if !progress.rotations.is_empty() { crate::disk::require_identity_revision(&directory.path, &cipher)?; }
            write_metadata(&path, &cipher, STATE_AAD, &progress)?;
            let sql_v4 = Arc::new(progress.sql_v4.into());
            let sql_policy_index = Arc::new(progress.sql_policy_index.unwrap_or(0).into());
            Ok((Self { directory, cipher, applier, progress, sql_v4, sql_policy_index, snapshot_publication_failed: false, identity_policy: None }, logs))
        })();
        result.map_err(storage_error)
    }

    pub(crate) fn initialize(directory: &DirectoryLock, cipher: &Aes256GcmCipher) -> io::Result<()> {
        write_metadata(&directory.path.join(STATE_FILE), cipher, STATE_AAD, &Progress::default())
    }

    pub(crate) fn seed(directory: &DirectoryLock, cipher: &Aes256GcmCipher, applier: &dyn Applier,
        vote: crate::Vote, members: std::collections::BTreeMap<u64, openraft::BasicNode>,
    ) -> io::Result<LogId> {
        use openraft::vote::RaftLeaderId;
        let boundary = LogId::new(vote.leader_id().to_committed(), 0);
        let membership = openraft::Membership::new(vec![members.keys().copied().collect()], members).map_err(io::Error::other)?;
        let mut progress = Progress { last_applied: Some(boundary), membership: StoredMembershipOf::<Types>::new(Some(boundary), membership),
            sql_v4: applier.seed_sql_v4(),
            sql_policy_index: applier.seed_sql_v4().then_some(boundary.index),
            ..Default::default() };
        if progress.sql_v4 && !applier.supports_sql_v4() { return Err(invalid("semente exige suporte ao SQL Raft V4")); }
        let mut image = SnapshotFile::stage(&directory.path)?;
        if !applier.capture_snapshot(&mut BoundedSnapshotWriter { file: &mut image.file, remaining: MAX_SNAPSHOT_BYTES })? {
            return Err(snapshot_unsupported());
        }
        let manifest = Self::image_manifest(&progress, &mut image, applier.sql_v3_enabled())?;
        if progress.sql_v4 { crate::disk::require_sql_v4_revision(&directory.path, cipher)?; }
        let published = image.publish(&directory.path, manifest)?;
        Self::persist_snapshot(directory, cipher, &mut progress, published)?;
        Ok(boundary)
    }

    pub(crate) fn open(
        directory: Arc<DirectoryLock>,
        cipher: Arc<Aes256GcmCipher>,
        applier: Arc<dyn Applier>,
    ) -> CasResult<Self> {
        let progress = Progress::read(&directory.path, &cipher)?;
        if progress.sql_v4 && !applier.supports_sql_v4() { return Err(storage_error(invalid("nó exige suporte ao SQL Raft V4"))); }
        if progress.sql_v4 { crate::disk::require_sql_v4_revision(&directory.path, &cipher).map_err(storage_error)?; }
        if progress.shard_records.values().any(|record| applier.shard_group() != Some(record.coordinator)) {
            return Err(storage_error(invalid("metadados de shard incompatíveis com o motor local")));
        }
        if let Some(snapshot) = &progress.snapshot {
            if !applier.snapshots_enabled() {
                return Err(storage_error(invalid("motor Raft não suporta o snapshot persistido")));
            }
            SnapshotFile::open(&directory.path, snapshot).and_then(|mut data| data.verify()).map_err(storage_error)?;
            if !covers(progress.last_applied, snapshot.manifest.validate().map_err(storage_error)?) {
                return Err(storage_error(invalid("snapshot Raft adiante da materialização")));
            }
            if snapshot.manifest.sql_v4() && !progress.sql_v4 {
                return Err(storage_error(invalid("snapshot SQL Raft V4 não corresponde ao progresso")));
            }
        }
        applier.verify_snapshot_startup(progress.last_applied.map(|last| {
            let leader = last.committed_leader_id();
            (last.index, LeaderEpoch { term: leader.term, node_id: leader.node_id })
        })).map_err(storage_error)?;
        applier.mark_generations_on_open(progress.recovery.as_ref().map(|checkpoint| checkpoint.proof.generation));
        remove_capture_stages(&directory.path).map_err(storage_error)?;
        let sql_v4 = Arc::new(progress.sql_v4.into());
        let sql_policy_index = Arc::new(progress.sql_policy_index.unwrap_or(0).into());
        Ok(Self { directory, cipher, applier, progress, sql_v4, sql_policy_index, snapshot_publication_failed: false, identity_policy: None })
    }

    fn ensure_snapshot_publication(&self) -> io::Result<()> {
        if self.snapshot_publication_failed {
            return Err(io::Error::other("publicação de snapshot Raft com resultado indeterminado"));
        }
        Ok(())
    }

    pub(crate) fn verified_snapshot_boundary(directory: &DirectoryLock, cipher: &Aes256GcmCipher) -> io::Result<Option<LogId>> {
        let mut verified = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
        let path = &directory.path;
        let progress: Progress = read_metadata(&path.join(STATE_FILE), cipher, STATE_AAD)?;
        // A escrita pode coincidir com apply de uma entrada posterior. A imagem selecionada
        // é imutável e já durável; o marcador de aplicação não invalida esse prefixo.
        let Some(snapshot) = progress.snapshot else { return Ok(None); };
        let mut image = SnapshotFile::open(path, &snapshot)?;
        if *verified == Some(snapshot.generation) && image.file.metadata()?.len() == snapshot.manifest.len {
            return snapshot.manifest.validate().map(Some);
        }
        let boundary = image.verify()?.validate()?;
        *verified = Some(snapshot.generation);
        Ok(Some(boundary))
    }

    pub(crate) fn verify_installed_snapshot(directory: &DirectoryLock, cipher: &Aes256GcmCipher, applied: LogId) -> io::Result<()> {
        let progress: Progress = read_metadata(&directory.path.join(STATE_FILE), cipher, STATE_AAD)?;
        let published = progress.snapshot.as_ref().filter(|snapshot| {
            progress.applying.is_none() && progress.last_applied == Some(applied)
                && snapshot.manifest.meta.last_log_id == Some(applied)
                && snapshot.manifest.meta.last_membership == progress.membership
        }).ok_or_else(|| invalid("estado do snapshot Raft não comprova instalação concluída"))?;
        SnapshotFile::open(&directory.path, published)?.verify()?;
        Ok(())
    }

    pub(crate) fn verify_shutdown(path: &Path, cipher: &Aes256GcmCipher, committed: Option<LogId>) -> CasResult<()> {
        let progress = Progress::read(path, cipher)?;
        if let Some(snapshot) = &progress.snapshot {
            SnapshotFile::open(path, snapshot).and_then(|mut file| file.verify()).map_err(storage_error)?;
        }
        if let Some(committed) = committed {
            if progress.last_applied.is_some_and(|applied| applied == committed || applied.index > committed.index) {
                return Ok(());
            }
            return Err(CasError::Storage(format!(
                "encerramento Raft incompleto: aplicação não cobre o commit local {committed}"
            )));
        }
        Ok(())
    }

    pub(crate) fn last_applied(&self) -> Option<LogId> {
        self.progress.last_applied
    }

    pub(crate) fn shard_record(path: &Path, cipher: &Aes256GcmCipher, transaction: Uuid) -> io::Result<Option<ShardRecord>> {
        let progress: Progress = read_metadata(&path.join(STATE_FILE), cipher, STATE_AAD)?;
        if progress.applying.is_some() { return Err(invalid("estado de shard ainda em aplicação")); }
        Ok(progress.shard_records.get(&transaction).cloned())
    }

    pub(crate) fn unreleased_shard_records(path: &Path, cipher: &Aes256GcmCipher) -> io::Result<Vec<(Uuid, ShardRecord)>> {
        let progress: Progress = read_metadata(&path.join(STATE_FILE), cipher, STATE_AAD)?;
        if progress.applying.is_some() { return Err(invalid("estado de shard ainda em aplicação")); }
        Ok(progress.shard_records.into_iter().filter(|(_, record)| !record.released).collect())
    }

    pub(crate) fn requires_peer_tls(&self) -> bool {
        !self.progress.replacements.is_empty()
    }

    pub(crate) fn replacements(directory: &Path, cipher: &Aes256GcmCipher) -> io::Result<Vec<RecordedReplacement>> {
        read_metadata::<Progress>(&directory.join(STATE_FILE), cipher, STATE_AAD).map(|progress| progress.replacements)
    }

    /// Com uma entrada em aplicação, o arquivo ainda traz a configuração da última aplicada: serve do mesmo jeito.
    pub(crate) fn peer_configuration(directory: &Path, cipher: &Aes256GcmCipher) -> io::Result<PeerConfiguration> {
        let progress: Progress = read_metadata(&directory.join(STATE_FILE), cipher, STATE_AAD)?;
        Ok((progress.membership, progress.replacements, progress.rotations))
    }

    pub(crate) fn set_identity_policy(&mut self, policy: Arc<IdentityPolicy>) {
        self.identity_policy = Some(policy);
    }

    pub(crate) fn awaiting_first_snapshot(directory: &Path, cipher: &Aes256GcmCipher) -> io::Result<bool> {
        let progress: Progress = read_metadata(&directory.join(STATE_FILE), cipher, STATE_AAD)?;
        Ok(progress.last_applied.is_none() && progress.snapshot.is_none() && progress.applying.is_none()
            && progress.membership.log_id().is_none() && progress.replacements.is_empty())
    }

    fn persist_snapshot(directory: &DirectoryLock, cipher: &Aes256GcmCipher, progress: &mut Progress, snapshot: PublishedSnapshot) -> io::Result<()> {
        let mut verified = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
        Self::refresh_image(directory, cipher, progress, *verified)?;
        Self::persist_snapshot_locked(directory, cipher, progress, snapshot, &mut verified)
    }

    fn persist_snapshot_locked(directory: &DirectoryLock, cipher: &Aes256GcmCipher, progress: &mut Progress,
        snapshot: PublishedSnapshot, verified: &mut Option<Uuid>,
    ) -> io::Result<()> {
        let dir = &directory.path;
        let generation = snapshot.generation;
        let retired = progress.snapshot.replace(snapshot);
        let result = write_metadata(&dir.join(STATE_FILE), cipher, STATE_AAD, progress);
        if result.is_err() {
            // A troca pode ter ficado visível antes de o fsync falhar. O apply deve reler o seletor.
            *verified = Some(generation);
            return result;
        }
        *verified = Some(generation);
        if let Some(retired) = retired {
            if let Err(error) = std::fs::remove_file(snapshot_path(dir, retired.generation)) {
                tracing::warn!(%error, "imagem Raft anterior ainda retida");
            }
        }
        Ok(())
    }

    fn write_progress(directory: &DirectoryLock, cipher: &Aes256GcmCipher, progress: &mut Progress) -> io::Result<()> {
        let verified = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
        // O builder pode ter publicado entre duas entradas ou durante a execução SQL.
        Self::refresh_image(directory, cipher, progress, *verified)?;
        write_metadata(&directory.path.join(STATE_FILE), cipher, STATE_AAD, progress)
    }

    fn refresh_image(directory: &DirectoryLock, cipher: &Aes256GcmCipher, progress: &mut Progress, verified: Option<Uuid>) -> io::Result<()> {
        if verified.is_some() && progress.snapshot.as_ref().map(|image| image.generation) != verified {
            progress.snapshot = read_metadata::<Progress>(&directory.path.join(STATE_FILE), cipher, STATE_AAD)?.snapshot;
        }
        Ok(())
    }

    async fn capture(&mut self) -> io::Result<Option<SnapshotBuilder>> {
        if !self.applier.snapshots_enabled() || self.progress.last_applied.is_none() || self.progress.membership.log_id().is_none() {
            return Ok(None);
        }
        let directory = self.directory.clone();
        let cipher = self.cipher.clone();
        let applier = self.applier.clone();
        let mut progress = self.progress.clone();
        if progress.recovery.take().is_some() {
            let (directory, cipher, mut cleared) = (directory.clone(), cipher.clone(), progress.clone());
            self.progress = tokio::task::spawn_blocking(move || {
                Self::write_progress(&directory, &cipher, &mut cleared).map(|()| cleared)
            }).await.map_err(io::Error::other)??;
        }
        let captured = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let dir = &directory.path;
            {
                let verified = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
                Self::refresh_image(&directory, &cipher, &mut progress, *verified)?;
                if progress.snapshot.as_ref().is_some_and(|snapshot| snapshot.manifest.meta.last_log_id == progress.last_applied) {
                    return Ok(None);
                }
            }
            let capture = applier.begin_snapshot()?;
            if matches!(capture, SnapshotCapture::Deferred) { return Ok(None); }
            let sql_v3 = applier.sql_v3_enabled();
            let mut image = SnapshotFile::stage(dir)?;
            if let SnapshotCapture::Background(write) = capture {
                return Ok(Some(SnapshotBuilder::Background(Box::new(BackgroundCapture { directory, cipher, progress, image, write, force: false, sql_v3 }))));
            }
            if !applier.capture_snapshot(&mut BoundedSnapshotWriter { file: &mut image.file, remaining: MAX_SNAPSHOT_BYTES })? {
                return Ok(None);
            }
            let manifest = Self::seal_capture(&progress, &mut image, sql_v3)?;
            let mut publishing_state = false;
            match Self::finish_capture(&directory, &cipher, manifest, &mut image, &mut publishing_state) {
                Err(error) if !publishing_state => Err(error),
                result => Ok(Some(SnapshotBuilder::Ready(result.map(Box::new)))),
            }
        }).await.map_err(io::Error::other)?;
        if matches!(captured, Ok(Some(SnapshotBuilder::Ready(Err(_))))) {
            self.snapshot_publication_failed = true;
        }
        captured
    }

    fn image_manifest(progress: &Progress, image: &mut SnapshotFile, sql_v3: bool) -> io::Result<SnapshotManifest> {
        let len = image.file.metadata()?.len();
        let manifest = SnapshotManifest {
            meta: SnapshotMeta { last_log_id: progress.last_applied, last_membership: progress.membership.clone() },
            len, digest: hash(&mut image.file, len)?, format: if progress.sql_v4 { 3 } else if progress.rotations.is_empty() { 1 } else { 2 }, sql_v3,
            replacements: progress.replacements.clone(),
            rotations: progress.rotations.clone(),
            shard_records: progress.shard_records.clone(),
            sql_policy_index: progress.sql_policy_index,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn seal_capture(boundary: &Progress, image: &mut SnapshotFile, sql_v3: bool) -> io::Result<SnapshotManifest> {
        let manifest = Self::image_manifest(boundary, image, sql_v3)?;
        image.file.sync_all()?;
        Ok(manifest)
    }

    fn finish_capture(directory: &DirectoryLock, cipher: &Aes256GcmCipher, manifest: SnapshotManifest, image: &mut SnapshotFile,
        publishing_state: &mut bool,
    ) -> io::Result<SnapshotFile> {
        let mut verified = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
        let mut current: Progress = read_metadata(&directory.path.join(STATE_FILE), cipher, STATE_AAD)?;
        // Uma instalação concorrente pode ter avançado a fronteira durante a captura.
        if let Some(newer) = current.snapshot.as_ref().filter(|snapshot| snapshot.manifest.meta.last_log_id >= manifest.meta.last_log_id) {
            return SnapshotFile::open(&directory.path, newer);
        }
        let published = image.publish_synced(&directory.path, manifest, Uuid::new_v4())?;
        let snapshot = SnapshotFile::open(&directory.path, &published)?;
        *publishing_state = true;
        Self::persist_snapshot_locked(directory, cipher, &mut current, published, &mut verified)?;
        Ok(snapshot)
    }

    async fn apply_entry(&mut self, entry: Entry) -> io::Result<()> {
        self.ensure_snapshot_publication()?;
        let index = entry.log_id.index;
        if self.progress.last_applied.map_or(Some(0), |id| id.index.checked_add(1)) != Some(index) {
            return Err(invalid("entrada Raft aplicada fora de ordem"));
        }

        let directory = self.directory.clone();
        let cipher = self.cipher.clone();
        let applier = self.applier.clone();
        let identities = self.identity_policy.clone();
        let sql_v4 = self.sql_v4.clone();
        let sql_policy_index = self.sql_policy_index.clone();
        let mut next = self.progress.clone();
        self.progress = tokio::task::spawn_blocking(move || {
            let leader = entry.log_id.committed_leader_id();
            let epoch = LeaderEpoch { term: leader.term, node_id: leader.node_id };
            let command = is_sql_command(&entry);
            next.recovery = None;
            next.applying = Some(index);
            Self::write_progress(&directory, &cipher, &mut next)?;
            match entry.payload {
                EntryPayload::Normal(Payload::Sql(payload)) => applier.apply_committed(index, epoch, Some(&payload)),
                EntryPayload::Normal(Payload::SqlV2 { sql_v2 }) => applier.apply_sql_v2(index, epoch, &sql_v2),
                EntryPayload::Normal(Payload::SqlV3 { sql_v3 }) => applier.apply_sql_v3(index, epoch, &sql_v3),
                EntryPayload::Normal(Payload::SqlV4(record)) => {
                    if !applier.supports_sql_v4() { return Err(invalid("nó não suporta SQL Raft V4")); }
                    let entry = &record.sql_v4;
                    entry.validate(epoch)?;
                    match entry.body() {
                        crate::SqlV4Body::Enable { operator } => {
                            applier.apply_committed(index, epoch, None);
                            if !next.sql_v4 && applier.authorize_replacement(operator) {
                                crate::disk::require_sql_v4_revision(&directory.path, &cipher)?;
                                next.sql_v4 = true;
                                next.sql_policy_index = Some(index);
                            }
                        }
                        crate::SqlV4Body::Bootstrap => {
                            applier.apply_committed(index, epoch, None);
                            crate::disk::require_sql_v4_revision(&directory.path, &cipher)?;
                            if !next.sql_v4 { next.sql_policy_index = Some(index); }
                            next.sql_v4 = true;
                        }
                        _ if next.sql_v4 => applier.apply_sql_v4(index, entry, next.sql_policy_index.unwrap_or(0))?,
                        _ => return Err(invalid("entrada SQL Raft V4 anterior à ativação")),
                    }
                }
                EntryPayload::Normal(Payload::ReplaceNode(record)) => {
                    applier.apply_committed(index, epoch, None);
                    if applier.authorize_replacement(&record.operator) {
                        record_replacement(&mut next.replacements, &next.membership, record);
                    }
                }
                EntryPayload::Normal(Payload::RotateLeaf(record)) => {
                    applier.apply_committed(index, epoch, None);
                    if applier.authorize_replacement(&record.operator) {
                        rotation::apply(&mut next.rotations, &next.replacements, &next.membership, record.rotation, index);
                        if !next.rotations.is_empty() { crate::disk::require_identity_revision(&directory.path, &cipher)?; }
                    }
                }
                EntryPayload::Normal(Payload::Shard(change)) => {
                    if applier.shard_group() != Some(change.next.coordinator) { return Err(invalid("transição de shard fora do grupo coordenador")); }
                    applier.apply_committed(index, epoch, None);
                    apply_shard_transition(&mut next.shard_records, change);
                }
                EntryPayload::Membership(membership) => {
                    applier.apply_committed(index, epoch, None);
                    next.membership = StoredMembershipOf::<Types>::new(Some(entry.log_id), membership);
                }
                EntryPayload::Blank => applier.apply_committed(index, epoch, None),
            }
            if command && next.sql_v4 { next.sql_policy_index = Some(index); }
            next.applying = None;
            next.last_applied = Some(entry.log_id);
            Self::write_progress(&directory, &cipher, &mut next)?;
            if let Some(identities) = identities { identities.publish(&next.rotations)?; }
            sql_v4.store(next.sql_v4, std::sync::atomic::Ordering::Release);
            sql_policy_index.store(next.sql_policy_index.unwrap_or(0), std::sync::atomic::Ordering::Release);
            Ok::<_, io::Error>(next)
        }).await.map_err(|_| io::Error::other("aplicação Raft interrompida"))??;
        Ok(())
    }
}

impl RaftStateMachine<Types> for StateMachine {
    type SnapshotData = SnapshotFile;
    type SnapshotBuilder = SnapshotBuilder;

    async fn applied_state(&mut self) -> io::Result<(Option<LogId>, StoredMembershipOf<Types>)> {
        self.ensure_snapshot_publication()?;
        Ok((self.progress.last_applied, self.progress.membership.clone()))
    }

    async fn apply<S>(&mut self, mut entries: S) -> io::Result<()>
    where S: Stream<Item = io::Result<EntryResponder<Types>>> + Unpin + Send {
        while let Some(entry) = poll_fn(|cx| Pin::new(&mut entries).poll_next(cx)).await {
            let (entry, responder) = entry?;
            self.apply_entry(entry).await?;
            if let Some(responder) = responder {
                responder.send(());
            }
        }
        Ok(())
    }

    async fn try_create_snapshot_builder(&mut self, force: bool) -> Option<Self::SnapshotBuilder> {
        if let Err(error) = self.ensure_snapshot_publication() { return Some(SnapshotBuilder::Ready(Err(error))); }
        match self.capture().await {
            Ok(Some(SnapshotBuilder::Background(mut capture))) => {
                capture.force = force;
                Some(SnapshotBuilder::Background(capture))
            }
            Ok(Some(builder)) => Some(builder),
            Ok(None) if force => Some(self.get_snapshot_builder().await),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%error, "captura de snapshot Raft interrompida");
                if force { Some(self.get_snapshot_builder().await) } else { None }
            }
        }
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        SnapshotBuilder::Ready(self.get_current_snapshot().await.and_then(|snapshot| {
            snapshot.map(|snapshot| Box::new(snapshot.snapshot)).ok_or_else(snapshot_unsupported)
        }))
    }

    async fn install_snapshot(&mut self, meta: &SnapshotMetaOf<Types>, mut snapshot: SnapshotFile) -> io::Result<()> {
        self.ensure_snapshot_publication()?;
        if !self.applier.snapshots_enabled() { return Err(snapshot_unsupported()); }
        if let (Some(policy), Some(manifest)) = (&self.identity_policy, &snapshot.manifest) {
            policy.verify_snapshot(&manifest.rotations)?;
        }
        let directory = self.directory.clone();
        let cipher = self.cipher.clone();
        let applier = self.applier.clone();
        let mut progress = self.progress.clone();
        let meta = meta.clone();
        let (progress, mut prepared, receipt_slot) = tokio::task::spawn_blocking(move || {
            let dir = &directory.path;
            let manifest = snapshot.verify()?;
            if manifest.sql_v4() && !applier.supports_sql_v4() || !manifest.sql_v4() && progress.sql_v4 {
                return Err(invalid("versão SQL Raft incompatível na imagem"));
            }
            if manifest.shard_records.values().any(|record| applier.shard_group() != Some(record.coordinator)) {
                return Err(invalid("snapshot de shard incompatível com o motor local"));
            }
            let last = manifest.validate()?;
            if meta != manifest.meta || progress.last_applied.is_some_and(|prev| prev.index >= last.index) {
                return Err(invalid("fronteira inválida para instalar snapshot Raft"));
            }
            if let Some(prepared) = snapshot.prepared.as_mut() { prepared.begin_publication(); }
            if !manifest.rotations.is_empty() { crate::disk::require_identity_revision(dir, &cipher)?; }
            if manifest.sql_v4() { crate::disk::require_sql_v4_revision(dir, &cipher)?; }
            let published = snapshot.publish(dir, manifest)?;
            // Sem marca de aplicação: o motor novo fica em outra pasta e entra por uma troca só. Até `persist_snapshot`, valem o
            // estado, a imagem e o log anteriores, e depois de uma queda a recuperação refaz o motor inteiro por eles.
            progress.recovery = None;
            Self::write_progress(&directory, &cipher, &mut progress)?;
            let leader = last.committed_leader_id();
            let epoch = LeaderEpoch { term: leader.term, node_id: leader.node_id };
            if let Some(prepared) = snapshot.prepared.as_mut() {
                prepared.install(last.index, epoch)?;
            } else {
                applier.restore_snapshot(last.index, epoch, &mut snapshot.file)?;
            }
            progress.last_applied = Some(last);
            progress.membership = meta.last_membership;
            progress.replacements = published.manifest.replacements.clone();
            progress.rotations = published.manifest.rotations.clone();
            progress.shard_records = published.manifest.shard_records.clone();
            progress.sql_v4 = published.manifest.sql_v4();
            progress.sql_policy_index = published.manifest.sql_policy_index;
            Self::persist_snapshot(&directory, &cipher, &mut progress, published)?;
            Ok::<_, io::Error>((progress, snapshot.prepared.take(), snapshot.receipt_slot.take()))
        }).await.map_err(io::Error::other)??;
        self.progress = progress;
        self.sql_v4.store(self.progress.sql_v4, std::sync::atomic::Ordering::Release);
        self.sql_policy_index.store(self.progress.sql_policy_index.unwrap_or(0), std::sync::atomic::Ordering::Release);
        if let Some(identities) = &self.identity_policy { identities.publish(&self.progress.rotations)?; }
        if let Some(prepared) = prepared.as_mut() { prepared.complete(); }
        drop(prepared);
        drop(receipt_slot);
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<SnapshotOf<Types, SnapshotFile>>> {
        self.ensure_snapshot_publication()?;
        let (directory, cipher) = (self.directory.clone(), self.cipher.clone());
        tokio::task::spawn_blocking(move || {
            let _snapshot = directory.snapshots.lock().map_err(|_| io::Error::other("snapshot Raft indisponível"))?;
            let progress: Progress = read_metadata(&directory.path.join(STATE_FILE), &cipher, STATE_AAD)?;
            progress.snapshot.map(|published| {
                let snapshot = SnapshotFile::open(&directory.path, &published)?;
                Ok(Snapshot { meta: published.manifest.meta, snapshot })
            }).transpose()
        }).await.map_err(io::Error::other)?
    }
}

pub(crate) enum SnapshotBuilder {
    Ready(io::Result<Box<SnapshotFile>>),
    Background(Box<BackgroundCapture>),
}

pub(crate) struct BackgroundCapture {
    directory: Arc<DirectoryLock>,
    cipher: Arc<Aes256GcmCipher>,
    progress: Progress,
    image: SnapshotFile,
    write: crate::SnapshotWriter,
    force: bool,
    sql_v3: bool,
}

fn complete_background_capture(capture: BackgroundCapture) -> io::Result<SnapshotOf<Types, SnapshotFile>> {
    let BackgroundCapture { directory, cipher, progress, mut image, write, force, sql_v3 } = capture;
    let mut publishing_state = false;
    let result = write(&mut BoundedSnapshotWriter { file: &mut image.file, remaining: MAX_SNAPSHOT_BYTES })
        .and_then(|()| StateMachine::seal_capture(&progress, &mut image, sql_v3))
        .and_then(|manifest| StateMachine::finish_capture(&directory, &cipher, manifest, &mut image, &mut publishing_state));
    match result {
        Ok(snapshot) => built_snapshot(snapshot),
        Err(error) if !force && !publishing_state => {
            if error.kind() == io::ErrorKind::InvalidData {
                tracing::error!(%error, "Captura de snapshot Raft recusada por dados inválidos");
            } else {
                tracing::warn!(%error, "Captura de snapshot Raft adiada");
            }
            // OpenRaft 0.10.2 não aceita Option aqui; ignora meta sem fronteira.
            // Sem manifesto não há imagem disponível nem liberação de log.
            Ok(Snapshot { meta: SnapshotMeta::default(), snapshot: image })
        }
        Err(error) => Err(error),
    }
}

fn built_snapshot(snapshot: SnapshotFile) -> io::Result<SnapshotOf<Types, SnapshotFile>> {
    let meta = snapshot.manifest.as_ref().ok_or_else(snapshot_unsupported)?.meta.clone();
    Ok(Snapshot { meta, snapshot })
}

impl RaftSnapshotBuilder<Types> for SnapshotBuilder {
    type SnapshotData = SnapshotFile;

    async fn build_snapshot(&mut self) -> io::Result<SnapshotOf<Types, SnapshotFile>> {
        match std::mem::replace(self, Self::Ready(Err(snapshot_unsupported()))) {
            Self::Ready(result) => built_snapshot(*result?),
            Self::Background(capture) => tokio::task::spawn_blocking(move || complete_background_capture(*capture))
                .await.map_err(io::Error::other)?,
        }
    }
}

pub(crate) fn snapshot_unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "instalação de snapshot Raft desativada; use o log para recuperar o nó")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use openraft::entry::RaftEntry;
    use openraft::vote::RaftLeaderId;
    use openraft::{BasicNode, Membership};

    use super::*;
    use crate::Vote;

    #[test]
    fn abertura_entrega_prova_persistida_apos_validar_o_progresso() {
        #[derive(Default)]
        struct Fixture {
            verified: AtomicBool,
            proof: std::sync::Mutex<Option<Option<Uuid>>>,
        }
        impl Applier for Fixture {
            fn apply(&self, _index: u64, _payload: &[u8]) { unreachable!(); }

            fn verify_snapshot_startup(&self, _boundary: Option<(u64, LeaderEpoch)>) -> io::Result<()> {
                self.verified.store(true, Ordering::SeqCst);
                Ok(())
            }

            fn mark_generations_on_open(&self, proof: Option<Uuid>) {
                assert!(self.verified.load(Ordering::SeqCst));
                *self.proof.lock().unwrap() = Some(proof);
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_open_recovery_proof_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let vote = Vote::new_committed(1, 1);
        let boundary = LogId::new(vote.leader_id().to_committed(), 0);
        let generation = Uuid::new_v4();
        let mut progress = Progress { last_applied: Some(boundary), ..Default::default() };
        for proof in [None, Some(generation)] {
            progress.recovery = proof.map(|generation| RecoveryCheckpoint { boundary,
                proof: crate::RecoveryProof { generation, files: Default::default() }, replacements: None, rotations: Rotations::default(),
                sql_v4: false, sql_policy_index: None });
            write_metadata(&directory.path.join(STATE_FILE), &cipher, STATE_AAD, &progress).unwrap();
            let applier = Arc::new(Fixture::default());
            drop(StateMachine::open(directory.clone(), cipher.clone(), applier.clone()).unwrap());
            assert_eq!(*applier.proof.lock().unwrap(), Some(proof));
        }
        drop(directory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn decisao_de_shard_exige_preparo_e_release_exige_finalizacao() {
        let id = Uuid::new_v4();
        let initial = ShardRecord { coordinator: 1, participants: [1, 2].into(), prepared: Default::default(),
            finalized: Default::default(), decision: None, released: false, plan: Some("plano de fixture".into()) };
        let mut records = ShardRecords::new();
        let transition = |records: &mut ShardRecords, expected: Option<&ShardRecord>, next: &ShardRecord| {
            apply_shard_transition(records, ShardTransition { shard_transaction: id, expected: expected.cloned(), next: next.clone() });
        };
        transition(&mut records, None, &initial);
        transition(&mut records, None, &initial);
        assert_eq!(records.len(), 1);

        let mut commit = initial.clone();
        commit.decision = Some(ShardDecision::Commit);
        transition(&mut records, Some(&initial), &commit);
        assert_eq!(records[&id], initial);

        let mut prepared = initial.clone();
        prepared.prepared = prepared.participants.clone();
        transition(&mut records, Some(&initial), &prepared);
        commit.prepared = prepared.prepared.clone();
        transition(&mut records, Some(&prepared), &commit);
        let mut opposite = commit.clone();
        opposite.decision = Some(ShardDecision::Abort);
        transition(&mut records, Some(&commit), &opposite);
        assert_eq!(records[&id], commit);

        let mut done = commit.clone();
        done.finalized = done.participants.clone();
        let mut released = done.clone();
        released.released = true;
        released.plan = None;
        transition(&mut records, Some(&commit), &released);
        assert_eq!(records[&id], commit);
        transition(&mut records, Some(&commit), &done);
        transition(&mut records, Some(&done), &released);
        transition(&mut records, Some(&done), &released);
        assert_eq!(records[&id], released);
    }

    #[tokio::test]
    async fn entrada_sql_v2_repetida_nao_reaplica_o_indice() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Applied(AtomicUsize);
        impl Applier for Applied {
            fn apply(&self, _index: u64, _payload: &[u8]) { unreachable!(); }
            fn apply_sql_v2(&self, index: u64, _epoch: LeaderEpoch, _payload: &[u8]) {
                assert_eq!(index, self.0.fetch_add(1, Ordering::SeqCst) as u64);
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_v2_repeat_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let applier = Arc::new(Applied(AtomicUsize::new(0)));
        let mut state = StateMachine::open(directory, cipher, applier.clone()).unwrap();
        let vote = Vote::new_committed(1, 1);
        let entry = Entry { log_id: LogId::new(vote.leader_id().to_committed(), 0),
            payload: EntryPayload::Normal(Payload::SqlV2 { sql_v2: Vec::new() }) };
        state.apply_entry(entry.clone()).await.unwrap();
        assert!(state.apply_entry(entry).await.is_err());
        assert_eq!(applier.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn v4_ativacao_ordenada_reconfere_autoridade_e_resiste_ao_snapshot() {
        struct Fixture;
        impl Applier for Fixture {
            fn apply(&self, _: u64, _: &[u8]) { unreachable!(); }
            fn snapshots_enabled(&self) -> bool { true }
            fn supports_sql_v4(&self) -> bool { true }
            fn authorize_replacement(&self, operator: &crate::ReplacementOperator) -> bool { operator.principal_id == 1 }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> { output.write_all(b"checkpoint").map(|()| true) }
        }
        let dir = std::env::temp_dir().join(format!("cassql_v4_apply_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let leader = Vote::new_committed(1, 1).leader_id().to_committed();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut machine = StateMachine::open(directory.clone(), cipher.clone(), Arc::new(Fixture)).unwrap();
        let nodes = std::collections::BTreeMap::from([(1, openraft::BasicNode::new("127.0.0.1:17760"))]);
        let membership = openraft::Membership::new(vec![[1].into_iter().collect()], nodes).unwrap();
        machine.apply_entry(Entry { log_id: LogId::new(leader, 0), payload: EntryPayload::Membership(membership) }).await.unwrap();
        let activate = |index, principal_id| {
            let sql_v4 = crate::SqlV4::new(Uuid::from_u128(u128::from(index) + 1), epoch, crate::SqlV4Body::Enable {
                operator: crate::ReplacementOperator { login: "operador".into(), principal_id },
            }).unwrap();
            Entry { log_id: LogId::new(leader, index), payload: EntryPayload::Normal(Payload::SqlV4(crate::SqlV4Record { sql_v4 })) }
        };
        machine.apply_entry(activate(1, 2)).await.unwrap();
        assert!(!machine.progress.sql_v4);
        machine.apply_entry(activate(2, 1)).await.unwrap();
        machine.apply_entry(activate(3, 1)).await.unwrap();
        assert!(machine.progress.sql_v4);
        let captured = machine.capture().await.unwrap().expect("imagem publicada");
        assert!(matches!(captured, SnapshotBuilder::Ready(Ok(_))));
        drop(machine);
        let reopened = StateMachine::open(directory, cipher, Arc::new(Fixture)).unwrap();
        assert!(reopened.progress.snapshot.as_ref().unwrap().manifest.sql_v4());
        assert!(reopened.progress.sql_v4);
        assert_eq!(reopened.progress.sql_policy_index, Some(2));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progresso_e_manifesto_legados_preservam_bytes_sem_politica_v4() {
        let progress = Progress::default();
        let bytes = serde_json::to_vec(&progress).unwrap();
        assert_eq!(bytes, br#"{"last_applied":null,"membership":{"log_id":null,"membership":{"configs":[],"nodes":{}}},"applying":null,"snapshot":null}"#);
        let legacy = format!(r#"{{"meta":{{"last_log_id":null,"last_membership":{{"log_id":null,"membership":{{"configs":[],"nodes":{{}}}}}},"snapshot_id":"antigo"}},"len":9,"digest":{},"format":1}}"#,
            serde_json::to_string(&[0u8; 32]).unwrap());
        let manifest: SnapshotManifest = serde_json::from_str(&legacy).unwrap();
        assert_eq!(serde_json::to_string(&manifest).unwrap(), legacy.replace("antigo", ""));
    }

    #[tokio::test]
    async fn v4_seguidor_aplica_sem_imagem_local() {
        struct Fixture;
        impl Applier for Fixture {
            fn apply(&self, _index: u64, _payload: &[u8]) { unreachable!(); }
            fn supports_sql_v4(&self) -> bool { true }
            fn apply_sql_v4(&self, _: u64, _: &crate::SqlV4, _: u64) -> io::Result<()> { Ok(()) }
        }
        let dir = std::env::temp_dir().join(format!("cassql_v4_no_image_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(2, &cipher).unwrap();
        let mut machine = StateMachine::open(directory, cipher, Arc::new(Fixture)).unwrap();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let leader = Vote::new_committed(1, 1).leader_id().to_committed();
        for (index, body) in [crate::SqlV4Body::Bootstrap, crate::SqlV4Body::Command { command_json: "{}".into() }].into_iter().enumerate() {
            let sql_v4 = crate::SqlV4::new(Uuid::new_v4(), epoch, body).unwrap();
            let entry = Entry { log_id: LogId::new(leader, index as u64), payload: EntryPayload::Normal(Payload::SqlV4(crate::SqlV4Record { sql_v4 })) };
            machine.apply_entry(entry).await.unwrap();
        }
        assert!(machine.progress.sql_v4);
        assert!(machine.progress.snapshot.is_none());
        assert_eq!(machine.last_applied().unwrap().index, 1);
        drop(machine);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reabre_instalacao_concluida_antes_da_troca_do_log() {
        use openraft::storage::{IOFlushed, RaftLogStorage};
        use openraft::RaftLogReader;

        struct Fixture(PathBuf);
        impl Applier for Fixture {
            fn apply(&self, _index: u64, _payload: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn restore_snapshot(&self, _index: u64, _epoch: LeaderEpoch, input: &mut dyn Read) -> io::Result<()> {
                let mut file = File::create_new(&self.0)?;
                io::copy(input, &mut file)?;
                file.sync_all()
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_snapshot_install_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let (mut log, _) = crate::LogStore::open(directory.clone(), cipher.clone(), None).unwrap();
        let applier = Arc::new(Fixture(dir.join("applied.fixture")));
        let mut state = StateMachine::open(directory.clone(), cipher.clone(), applier.clone()).unwrap();
        let old_vote = Vote::new_committed(1, 1);
        let old = LogId::new(old_vote.leader_id().to_committed(), 0);
        let newer = Vote::new_committed(2, 1);
        let applied = LogId::new(newer.leader_id().to_committed(), 4);
        let members = Membership::new(vec![[1].into_iter().collect()],
            std::collections::BTreeMap::from([(1, BasicNode::default())])).unwrap();
        let meta = SnapshotMeta { last_log_id: Some(applied), last_membership: StoredMembershipOf::<Types>::new(Some(old), members) };
        log.append([Entry::new_blank(old)], IOFlushed::noop()).await.unwrap();
        log.save_vote(&newer).await.unwrap();
        log.save_committed(Some(old)).await.unwrap();

        let mut snapshot = SnapshotFile::stage(&dir).unwrap();
        let bytes = b"checkpoint";
        snapshot.file.write_all(bytes).unwrap();
        snapshot.manifest = Some(SnapshotManifest { meta: meta.clone(), len: bytes.len() as u64, digest: Sha256::digest(bytes).into(), format: 1, sql_v3: false, replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default(), sql_policy_index: None });
        state.install_snapshot(&meta, snapshot).await.unwrap();
        // A nova geração pode chegar ao disco, mas a troca de hard.raft falha.
        let selector_stage = dir.join("hard.tmp");
        std::fs::create_dir(&selector_stage).unwrap();
        let hard_before = std::fs::read(dir.join("hard.raft")).unwrap();
        assert!(log.purge(applied).await.is_err());
        assert!(dir.join("log-alt.raft").is_file());
        assert_eq!(std::fs::read(dir.join("hard.raft")).unwrap(), hard_before);
        assert_eq!(log.get_log_state().await.unwrap().last_log_id, Some(old));
        std::fs::rename(selector_stage, dir.join("selector-block.fixture")).unwrap();
        drop(log);
        drop(state);

        let state = StateMachine::open(directory.clone(), cipher.clone(), applier).unwrap();
        let mut pending = state.progress.clone();
        pending.applying = Some(applied.index);
        write_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD, &pending).unwrap();
        assert!(StateMachine::peer_configuration(&dir, &cipher).is_ok(), "identidade legível durante a aplicação");
        let log_before = std::fs::read(dir.join("log.raft")).unwrap();
        assert!(crate::LogStore::open(directory.clone(), cipher.clone(), Some(applied)).is_err());
        assert_eq!(std::fs::read(dir.join("log.raft")).unwrap(), log_before);
        assert_eq!(std::fs::read(dir.join("hard.raft")).unwrap(), hard_before);
        write_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD, &state.progress).unwrap();

        let open = || crate::LogStore::open(directory.clone(), cipher.clone(), state.last_applied()).unwrap().0;
        let (mut old_log, _) = crate::LogStore::open(directory.clone(), cipher.clone(), Some(old)).unwrap();
        old_log.save_vote(&old_vote).await.unwrap();
        drop(old_log);
        assert!(crate::LogStore::open(directory.clone(), cipher.clone(), Some(applied)).is_err());
        let (mut old_log, _) = crate::LogStore::open(directory.clone(), cipher.clone(), Some(old)).unwrap();
        old_log.save_vote(&newer).await.unwrap();
        let missing = LogId::new(old_vote.leader_id().to_committed(), old.index + 1);
        old_log.save_committed(Some(missing)).await.unwrap();
        drop(old_log);
        assert!(crate::LogStore::open(directory.clone(), cipher.clone(), Some(applied)).is_err());
        assert_eq!(std::fs::read(dir.join("log.raft")).unwrap(), log_before);
        std::fs::write(dir.join("hard.raft"), hard_before).unwrap();

        let mut log = open();
        assert_eq!(log.get_log_state().await.unwrap().last_purged_log_id, Some(applied));
        assert_eq!(log.read_vote().await.unwrap(), Some(newer));
        assert_eq!(log.read_committed().await.unwrap(), Some(old));
        let suffix = LogId::new(newer.leader_id().to_committed(), applied.index + 1);
        log.append([Entry::new_blank(suffix)], IOFlushed::noop()).await.unwrap();
        drop(log);
        let entries = open().try_get_log_entries(..).await.unwrap();
        assert_eq!(entries.iter().map(|entry| entry.log_id).collect::<Vec<_>>(), vec![suffix]);
        assert_eq!(std::fs::read(dir.join("applied.fixture")).unwrap(), bytes);
    }

    /// Queda em cada ponto entre a escrita do log, o fsync e a troca de `hard.raft`: o nó volta com tudo o que confirmou, sem a
    /// entrada que não chegou a confirmar, e aceita essa mesma posição de novo.
    #[tokio::test]
    async fn queda_entre_o_log_e_o_estado_descarta_so_o_que_nao_foi_confirmado() {
        use openraft::storage::{IOFlushed, RaftLogStorage};

        struct Fixture;
        struct Replay;
        impl crate::SnapshotRecovery for Replay {
            fn apply(&mut self, _: u64, _: LeaderEpoch, _: Option<&[u8]>) {}
            fn checkpoint(&mut self) -> io::Result<Option<crate::RecoveryProof>> { Ok(None) }
            fn preserve_checkpoint(&mut self) {}
            fn publish(self: Box<Self>, _: u64, _: LeaderEpoch) -> io::Result<()> { Ok(()) }
        }
        impl Applier for Fixture {
            fn apply(&self, _: u64, _: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> { output.write_all(&[7; 64]).map(|()| true) }
            fn prepare_recovery(&self, _: File, _: LeaderEpoch) -> io::Result<Box<dyn crate::SnapshotRecovery>> { Ok(Box::new(Replay)) }
        }
        let open = |dir: &Path| Arc::new(DirectoryLock::open(dir, tokio::sync::oneshot::channel().0).unwrap());
        let root = std::env::temp_dir().join(format!("cassql_raft_queda_{}", Uuid::new_v4()));
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let nodes = std::collections::BTreeMap::from([(1, BasicNode::default())]);
        let vote = Vote::new_committed(1, 1);
        let id = |index| LogId::new(vote.leader_id().to_committed(), index);
        let sql = |index: u64| Entry { log_id: id(index), payload: EntryPayload::Normal(Payload::Sql(vec![b'x'; 2000])) };
        let base = root.join("base");
        let (synced, written) = {
            let directory = open(&base);
            directory.bootstrap(1, &cipher).unwrap();
            let (mut log, _) = LogStore::open(directory.clone(), cipher.clone(), None).unwrap();
            let mut state = StateMachine::open(directory.clone(), cipher.clone(), Arc::new(Fixture)).unwrap();
            let members = Membership::new(vec![[1].into_iter().collect()], nodes.clone()).unwrap();
            log.save_vote(&vote).await.unwrap();
            log.append([Entry::new_membership(id(0), members.clone()), sql(1), sql(2)], IOFlushed::noop()).await.unwrap();
            log.save_committed(Some(id(2))).await.unwrap();
            state.apply_entry(Entry::new_membership(id(0), members)).await.unwrap();
            state.capture().await.unwrap().unwrap().build_snapshot().await.unwrap();
            let synced = std::fs::read(base.join("log.raft")).unwrap();
            // O registro chega ao arquivo, e a troca de hard.raft falha: `append` devolve erro e nada é confirmado.
            std::fs::create_dir(base.join("hard.tmp")).unwrap();
            assert!(log.append([sql(3)], IOFlushed::noop()).await.is_err());
            std::fs::remove_dir(base.join("hard.tmp")).unwrap();
            (synced, std::fs::read(base.join("log.raft")).unwrap())
        };
        assert!(written.starts_with(&synced) && written.len() > synced.len() + 2000);
        let copy = |name: &str, log: &[u8]| {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            for entry in std::fs::read_dir(&base).unwrap().flatten().filter(|entry| entry.file_name() != "node.lock") {
                std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
            }
            std::fs::write(dir.join("log.raft"), log).unwrap();
            dir
        };

        let header = synced.len() + 8;
        let torn = |len: usize, fill: u8| { let mut bytes = written[..len].to_vec(); bytes.resize(written.len(), fill); bytes };
        let mut failures = Vec::new();
        for (point, bytes) in [
            ("antes da escrita", synced.clone()), ("cabeçalho pela metade", written[..synced.len() + 5].to_vec()),
            ("só o cabeçalho", written[..header].to_vec()), ("registro pela metade", written[..header + 900].to_vec()),
            ("tamanho no disco, conteúdo não", torn(header + 900, 0)), ("setor antigo no meio", torn(header + 512, 0xA5)),
            ("lixo no lugar do registro", torn(synced.len(), 9)), ("antes do fsync", written[..written.len() - 1].to_vec()),
            ("entre o fsync e hard.raft", written.clone()),
        ] {
            let dir = copy(point, &bytes);
            let mut result = Ok(());
            for _ in 0..2 {
                result = match StateMachine::recover(open(&dir), cipher.clone(), Arc::new(Fixture), &nodes, false) {
                    Err(error) => Err(error.to_string()),
                    Ok((state, mut log)) => {
                        assert_eq!(state.last_applied(), Some(id(2)), "{point}");
                        assert_eq!(log.get_log_state().await.unwrap().last_log_id, Some(id(2)), "{point}");
                        assert_eq!(std::fs::read(dir.join("log.raft")).unwrap(), synced, "{point}");
                        Ok(())
                    }
                };
            }
            if result.is_ok() {
                let (_, mut log) = StateMachine::recover(open(&dir), cipher.clone(), Arc::new(Fixture), &nodes, false).unwrap();
                log.append([sql(3)], IOFlushed::noop()).await.unwrap();
                assert_eq!(log.get_log_state().await.unwrap().last_log_id, Some(id(3)), "{point}");
            }
            eprintln!("cauda: {point}: {}", result.as_ref().err().map_or("ok", String::as_str));
            if result.is_err() { failures.push(point); }
        }

        // Dano na parte sincronizada continua recusado, e a cauda fica no lugar.
        let mut damaged = written.clone();
        damaged[synced.len() / 2] ^= 1;
        let dir = copy("dano", &damaged);
        let error = StateMachine::recover(open(&dir), cipher.clone(), Arc::new(Fixture), &nodes, false).err().unwrap().to_string();
        assert!(error.contains("CRC inválido"), "{error}");
        assert_eq!(std::fs::read(dir.join("log.raft")).unwrap(), damaged);
        std::fs::remove_dir_all(root).unwrap();
        assert!(failures.is_empty(), "o nó não voltou: {failures:?}");
    }

    /// Queda em cada ponto da instalação de um snapshot, com o último commit gravado ou perdido: o nó volta pela recuperação, duas
    /// vezes seguidas, e cada entrada é refeita uma vez só.
    #[tokio::test]
    async fn queda_na_instalacao_do_snapshot_reabre_o_no() {
        use openraft::storage::{IOFlushed, RaftLogStorage};
        use std::sync::Mutex;

        #[derive(Default)]
        struct Fixture { copy: Mutex<Option<(PathBuf, PathBuf)>>, replayed: Arc<Mutex<Vec<u64>>> }
        struct Replay(Arc<Mutex<Vec<u64>>>);
        impl crate::SnapshotRecovery for Replay {
            fn apply(&mut self, index: u64, _: LeaderEpoch, _: Option<&[u8]>) { self.0.lock().unwrap().push(index); }
            fn checkpoint(&mut self) -> io::Result<Option<crate::RecoveryProof>> { Ok(None) }
            fn preserve_checkpoint(&mut self) {}
            fn publish(self: Box<Self>, _: u64, _: LeaderEpoch) -> io::Result<()> { Ok(()) }
        }
        impl Applier for Fixture {
            fn apply(&self, _: u64, _: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> { output.write_all(&[7; 64]).map(|()| true) }
            fn restore_snapshot(&self, _: u64, _: LeaderEpoch, _: &mut dyn Read) -> io::Result<()> {
                // O disco como fica se o processo morrer enquanto o motor é trocado.
                let (from, to) = self.copy.lock().unwrap().take().unwrap();
                copy(&from, &to);
                Ok(())
            }
            fn prepare_recovery(&self, _: File, _: LeaderEpoch) -> io::Result<Box<dyn crate::SnapshotRecovery>> {
                self.replayed.lock().unwrap().clear();
                Ok(Box::new(Replay(self.replayed.clone())))
            }
        }
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten().filter(|entry| entry.file_name() != "node.lock") {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }

        let open = |dir: &Path| Arc::new(DirectoryLock::open(dir, tokio::sync::oneshot::channel().0).unwrap());
        let root = std::env::temp_dir().join(format!("cassql_raft_instala_{}", Uuid::new_v4()));
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let nodes = std::collections::BTreeMap::from([(1, BasicNode::default())]);
        let members = Membership::new(vec![[1].into_iter().collect()], nodes.clone()).unwrap();
        let vote = Vote::new_committed(1, 1);
        let id = |index| LogId::new(vote.leader_id().to_committed(), index);
        let sql = |index: u64| Entry { log_id: id(index), payload: EntryPayload::Normal(Payload::Sql(vec![b'x'; 200])) };

        let meta = SnapshotMeta { last_log_id: Some(id(10)), last_membership: StoredMembershipOf::<Types>::new(Some(id(0)), members.clone()) };
        let received = |dir: &Path| {
            let mut snapshot = SnapshotFile::stage(dir).unwrap();
            let bytes = b"imagem do lider";
            snapshot.file.write_all(bytes).unwrap();
            snapshot.manifest = Some(SnapshotManifest { meta: meta.clone(), len: bytes.len() as u64, digest: Sha256::digest(bytes).into(), format: 1, sql_v3: false, sql_policy_index: None,
                replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default() });
            snapshot
        };

        // (caso, pasta, última aplicada na volta, entradas refeitas)
        let mut cases = Vec::new();
        for (saved, last) in [(false, 4), (true, 4), (false, 12)] {
            let name = format!("log até {last}, commit {}", if saved { "gravado" } else { "perdido" });
            let at = |point: &str| root.join(format!("{point}-{saved}-{last}"));
            let base = at("base");
            let directory = open(&base);
            directory.bootstrap(1, &cipher).unwrap();
            let (mut log, _) = LogStore::open(directory.clone(), cipher.clone(), None).unwrap();
            let applier = Arc::new(Fixture::default());
            let mut state = StateMachine::open(directory.clone(), cipher.clone(), applier.clone()).unwrap();
            log.save_vote(&vote).await.unwrap();
            let entries: Vec<_> = std::iter::once(Entry::new_membership(id(0), members.clone())).chain((1..=last).map(sql)).collect();
            log.append(entries, IOFlushed::noop()).await.unwrap();
            log.save_committed(Some(id(2))).await.unwrap();
            state.apply_entry(Entry::new_membership(id(0), members.clone())).await.unwrap();
            state.capture().await.unwrap().unwrap().build_snapshot().await.unwrap();
            for index in 1..=2 { state.apply_entry(sql(index)).await.unwrap(); }
            if saved { log.save_committed(Some(id(4))).await.unwrap(); }
            let old_state = std::fs::read(base.join(STATE_FILE)).unwrap();

            *applier.copy.lock().unwrap() = Some((directory.path.clone(), at("durante")));
            state.install_snapshot(&meta, received(&directory.path)).await.unwrap();
            copy(&directory.path, &at("publicado"));
            copy(&directory.path, &root.join(format!("publicado-{saved}-{last}-b")));
            log.purge(id(10)).await.unwrap();
            copy(&directory.path, &at("trocado"));
            copy(&at("durante"), &at("imagem"));
            copy(&at("durante"), &root.join(format!("durante-{saved}-{last}-b")));
            std::fs::write(at("imagem").join(STATE_FILE), old_state).unwrap();

            let committed = if saved { 4 } else { 2 };
            let replayed: Vec<u64> = (1..=committed).collect();
            cases.push((format!("{name}: imagem no disco, estado antigo"), at("imagem"), committed, replayed.clone()));
            cases.push((format!("{name}: durante a troca do motor"), at("durante"), committed, replayed));
            cases.push((format!("{name}: estado publicado, log não trocado"), at("publicado"), 10, Vec::new()));
            cases.push((format!("{name}: log trocado"), at("trocado"), 10, Vec::new()));
        }

        let mut failures = Vec::new();
        for (case, dir, applied, replayed) in cases {
            let mut result = Ok(());
            for attempt in 0..2 {
                let applier = Arc::new(Fixture::default());
                result = match StateMachine::recover(open(&dir), cipher.clone(), applier.clone(), &nodes, false) {
                    Err(error) => Err(format!("não abriu: {error}")),
                    Ok((state, mut log)) => {
                        let seen = applier.replayed.lock().unwrap().clone();
                        let committed = log.read_committed().await.unwrap();
                        let last = log.get_log_state().await.unwrap().last_log_id.unwrap();
                        let next = if attempt == 1 { log.append([sql(last.index + 1)], IOFlushed::noop()).await } else { Ok(()) };
                        if state.last_applied() != Some(id(applied)) || seen != replayed || committed > state.last_applied() || last.index < applied || next.is_err() {
                            Err(format!("aplicada {:?}, refeitas {seen:?}, commit {committed:?}, última {last}, próxima {next:?}", state.last_applied()))
                        } else { Ok(()) }
                    }
                };
                if result.is_err() { break; }
            }
            eprintln!("caso: {case}: {}", result.as_ref().err().map_or("ok", String::as_str));
            if result.is_err() { failures.push(case); }
        }
        // Cauda sem fsync no log: também volta.
        let files = |dir: &Path| -> std::collections::BTreeMap<_, _> {
            std::fs::read_dir(dir).unwrap().flatten().filter(|entry| entry.file_name() != "node.lock")
                .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap())).collect()
        };
        let source = |to: &str| { let dir = root.join(to); copy(&root.join("publicado-true-4-b"), &dir); dir };
        let tail = source("cauda");
        let mut log = std::fs::read(tail.join("log.raft")).unwrap();
        log.extend([9; 700]);
        std::fs::write(tail.join("log.raft"), log).unwrap();
        let back = StateMachine::recover(open(&tail), cipher.clone(), Arc::new(Fixture::default()), &nodes, false);
        if back.map(|(state, _)| state.last_applied()).ok() != Some(Some(id(10))) { failures.push("cauda sem fsync".into()); }

        // Marca deixada pela versão anterior: a da instalação volta pela imagem antiga e pelo log; a de uma entrada sem commit e a
        // de uma já aplicada continuam recusadas, sem alterar nenhum arquivo.
        for (saved, mark, expected) in [(true, 10, Some(4)), (false, 10, Some(2)), (false, 3, None), (false, 2, None)] {
            let dir = root.join(format!("marca-{saved}-{mark}"));
            copy(&root.join(format!("durante-{saved}-4-b")), &dir);
            let mut progress: Progress = read_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD).unwrap();
            progress.applying = Some(mark);
            write_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD, &progress).unwrap();
            let before = files(&dir);
            let applier = Arc::new(Fixture::default());
            let result = StateMachine::recover(open(&dir), cipher.clone(), applier.clone(), &nodes, false);
            eprintln!("marca: {mark}, commit {}: {}", if saved { 4 } else { 2 }, result.as_ref().err().map_or("voltou".into(), ToString::to_string));
            let done = result.map(|(state, _)| state.last_applied().unwrap().index).ok();
            let replayed = applier.replayed.lock().unwrap().clone();
            if done != expected || replayed != (1..=expected.unwrap_or(0)).collect::<Vec<u64>>() || (expected.is_none() && files(&dir) != before) {
                failures.push(format!("marca {mark}: {done:?}, refeitas {replayed:?}"));
            }
        }

        // Aprendiz que ainda não tem imagem: sem a marca, ele segue esperando a primeira e a recebe de novo.
        let first = open(&root.join("aprendiz"));
        first.bootstrap(1, &cipher).unwrap();
        for (from, to) in [("aprendiz", "aprendiz-morto"), ("aprendiz-morto", "aprendiz-de-novo")] {
            let directory = if from == "aprendiz" { first.clone() } else { open(&root.join(from)) };
            assert!(StateMachine::awaiting_first_snapshot(&directory.path, &cipher).unwrap(), "{from}");
            let applier = Arc::new(Fixture::default());
            let mut state = StateMachine::open(directory.clone(), cipher.clone(), applier.clone()).unwrap();
            let (mut log, _) = LogStore::open(directory.clone(), cipher.clone(), state.last_applied()).unwrap();
            log.save_vote(&vote).await.unwrap();
            *applier.copy.lock().unwrap() = Some((directory.path.clone(), root.join(to)));
            state.install_snapshot(&meta, received(&directory.path)).await.unwrap();
            assert_eq!(state.last_applied(), Some(id(10)), "{from}");
        }
        eprintln!("caso: aprendiz morto antes de publicar o estado: ok");

        // O resto continua recusado, sem alterar nenhum arquivo.
        let image = |dir: &Path| {
            let progress: Progress = read_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD).unwrap();
            snapshot_path(dir, progress.snapshot.unwrap().generation)
        };
        for case in ["imagem adulterada", "imagem ausente", "aplicada além da imagem", "voto anterior ao snapshot", "voto anterior e cauda", "log cortado", "registro do log adulterado"] {
            let dir = source(case);
            match case {
                "imagem adulterada" => { let path = image(&dir); let mut bytes = std::fs::read(&path).unwrap(); bytes[3] ^= 1; std::fs::write(path, bytes).unwrap(); }
                "imagem ausente" => std::fs::remove_file(image(&dir)).unwrap(),
                "aplicada além da imagem" => {
                    let mut progress: Progress = read_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD).unwrap();
                    progress.last_applied = Some(id(11));
                    write_metadata(&dir.join(STATE_FILE), &cipher, STATE_AAD, &progress).unwrap();
                }
                "voto anterior ao snapshot" | "voto anterior e cauda" => {
                    let (mut log, _) = LogStore::open(open(&dir), cipher.clone(), Some(id(4))).unwrap();
                    log.save_vote(&Vote::new_committed(0, 1)).await.unwrap();
                    if case == "voto anterior e cauda" {
                        std::fs::OpenOptions::new().append(true).open(dir.join("log.raft")).unwrap().write_all(&[9; 700]).unwrap();
                    }
                }
                _ => {
                    let mut bytes = std::fs::read(dir.join("log.raft")).unwrap();
                    if case == "log cortado" { bytes.pop(); } else { let at = bytes.len() / 2; bytes[at] ^= 1; }
                    std::fs::write(dir.join("log.raft"), bytes).unwrap();
                }
            }
            let before = files(&dir);
            let result = StateMachine::recover(open(&dir), cipher.clone(), Arc::new(Fixture::default()), &nodes, false);
            eprintln!("recusa: {case}: {}", result.as_ref().err().map_or("ACEITO".into(), ToString::to_string));
            if result.is_ok() || files(&dir) != before { failures.push(format!("{case}: aceito ou alterado")); }
        }
        let _ = std::fs::remove_dir_all(root);
        assert!(failures.is_empty(), "o nó não voltou em {} casos: {failures:#?}", failures.len());
    }

    #[tokio::test]
    async fn captura_interrompida_preserva_snapshot_anterior() {
        struct Fixture(AtomicBool);
        impl Applier for Fixture {
            fn apply(&self, _index: u64, _payload: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> {
                output.write_all(b"checkpoint")?;
                if self.0.load(Ordering::Relaxed) { return Err(io::Error::other("captura interrompida na fixture")); }
                Ok(true)
            }
        }

        let dir = std::env::temp_dir().join(format!("cassql_snapshot_capture_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let applier = Arc::new(Fixture(AtomicBool::new(false)));
        let mut state = StateMachine::open(directory.clone(), cipher.clone(), applier.clone()).unwrap();
        let leader = Vote::new_committed(1, 1).leader_id().to_committed();
        let first = LogId::new(leader, 0);
        let members = Membership::new(vec![[1].into_iter().collect()],
            std::collections::BTreeMap::from([(1, BasicNode::default())])).unwrap();
        state.apply_entry(Entry::new_membership(first, members)).await.unwrap();
        state.capture().await.unwrap().unwrap().build_snapshot().await.unwrap();

        state.apply_entry(Entry::new_blank(LogId::new(leader, 1))).await.unwrap();
        applier.0.store(true, Ordering::Relaxed);
        assert!(state.try_create_snapshot_builder(false).await.is_none());
        assert_eq!(StateMachine::verified_snapshot_boundary(&directory, &cipher).unwrap(), Some(first));
        let mut previous = state.get_current_snapshot().await.unwrap().unwrap();
        let mut image = Vec::new();
        previous.snapshot.file.read_to_end(&mut image).unwrap();
        assert_eq!(image, b"checkpoint");
    }

    #[tokio::test]
    async fn falha_em_segundo_plano_nao_publica_nem_impede_proximo_apply() {
        struct Fixture;
        impl Applier for Fixture {
            fn apply(&self, _: u64, _: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn begin_snapshot(&self) -> io::Result<SnapshotCapture> {
                Ok(SnapshotCapture::Background(Box::new(|output| {
                    output.write_all(b"captura incompleta")?;
                    Err(io::ErrorKind::StorageFull.into())
                })))
            }
        }
        let dir = std::env::temp_dir().join(format!("cassql_snapshot_background_{}", Uuid::new_v4()));
        let (release, _) = tokio::sync::oneshot::channel();
        let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
        let cipher = Arc::new(Aes256GcmCipher::generate());
        directory.bootstrap(1, &cipher).unwrap();
        let leftover = dir.join(format!("snapshot-{}.stage", Uuid::new_v4()));
        let unrelated = dir.join("snapshot-preservar.stage");
        File::create(&leftover).unwrap();
        File::create(&unrelated).unwrap();
        let mut state = StateMachine::open(directory.clone(), cipher.clone(), Arc::new(Fixture)).unwrap();
        assert!(!leftover.exists());
        assert!(unrelated.exists());
        let leader = Vote::new_committed(1, 1).leader_id().to_committed();
        let first = LogId::new(leader, 0);
        let members = Membership::new(vec![[1].into_iter().collect()],
            std::collections::BTreeMap::from([(1, BasicNode::default())])).unwrap();
        state.apply_entry(Entry::new_membership(first, members)).await.unwrap();
        let snapshot = state.try_create_snapshot_builder(false).await.unwrap().build_snapshot().await.unwrap();
        assert_eq!(snapshot.meta.last_log_id, None);
        assert!(snapshot.snapshot.manifest.is_none());
        drop(snapshot);
        assert!(state.get_current_snapshot().await.unwrap().is_none());
        assert!(StateMachine::verified_snapshot_boundary(&directory, &cipher).unwrap().is_none());
        state.apply_entry(Entry::new_blank(LogId::new(leader, 1))).await.unwrap();
        drop((state, directory));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn marcador_v4_adiantado_nao_invalida_imagem_e_log_v3() {
        struct Fixture;
        impl crate::SnapshotRecovery for Fixture {
            fn apply(&mut self, _: u64, _: LeaderEpoch, _: Option<&[u8]>) {}
            fn checkpoint(&mut self) -> io::Result<Option<crate::RecoveryProof>> { Ok(None) }
            fn preserve_checkpoint(&mut self) {}
            fn publish(self: Box<Self>, _: u64, _: LeaderEpoch) -> io::Result<()> { Ok(()) }
        }
        impl Applier for Fixture {
            fn apply(&self, _: u64, _: &[u8]) {}
            fn snapshots_enabled(&self) -> bool { true }
            fn supports_sql_v4(&self) -> bool { true }
            fn sql_v3_enabled(&self) -> bool { true }
            fn capture_snapshot(&self, output: &mut dyn Write) -> io::Result<bool> { output.write_all(b"imagem V3").map(|()| true) }
            fn restore_snapshot(&self, _: u64, _: LeaderEpoch, _: &mut dyn Read) -> io::Result<()> { Ok(()) }
            fn prepare_recovery(&self, _: File, _: LeaderEpoch) -> io::Result<Box<dyn crate::SnapshotRecovery>> { Ok(Box::new(Fixture)) }
        }
        let cipher = Arc::new(Aes256GcmCipher::generate());
        let vote = Vote::new_committed(1, 1);
        let members = std::collections::BTreeMap::from([(1, openraft::BasicNode::default())]);
        for format in [1, 3] {
            let dir = std::env::temp_dir().join(format!("cassql_raft_v4_partial_{}", Uuid::new_v4()));
            let (release, _) = tokio::sync::oneshot::channel();
            let directory = Arc::new(DirectoryLock::open(&dir, release).unwrap());
            directory.bootstrap(1, &cipher).unwrap();
            let old = StateMachine::seed(&directory, &cipher, &Fixture, vote, members.clone()).unwrap();
            LogStore::seed(directory.clone(), cipher.clone(), vote, old).unwrap();
            // Estado em disco exato da interrupção: só o bootstrap foi substituído.
            let old_progress = std::fs::read(dir.join(STATE_FILE)).unwrap();
            crate::disk::require_sql_v4_revision(&dir, &cipher).unwrap();
            assert_eq!(std::fs::read(dir.join(STATE_FILE)).unwrap(), old_progress);
            let (mut reopened, log) = StateMachine::recover(directory.clone(), cipher.clone(), Arc::new(Fixture), &members, false).unwrap();
            assert!(!reopened.progress.sql_v4);
            assert_eq!(reopened.last_applied(), Some(old));
            let mut snapshot = SnapshotFile::stage(&dir).unwrap();
            snapshot.file.write_all(b"nova imagem").unwrap();
            let new = LogId::new(vote.leader_id().to_committed(), 1);
            let meta = SnapshotMeta { last_log_id: Some(new), last_membership: reopened.progress.membership.clone() };
            snapshot.manifest = Some(SnapshotManifest { meta: meta.clone(), len: 11, digest: Sha256::digest(b"nova imagem").into(),
                format, sql_v3: true, replacements: Vec::new(), rotations: Default::default(), shard_records: Default::default(),
                sql_policy_index: (format == 3).then_some(new.index) });
            reopened.install_snapshot(&meta, snapshot).await.unwrap();
            assert_eq!(reopened.progress.sql_v4, format == 3);
            drop((reopened, log, directory));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
