// Geração pura de T-SQL para administração de bancos (sem DOM; testável no Node).
// Dono: agente ADMIN-DB. Tudo que vem do usuário passa por qn()/qs().
import { qn, qs } from '../sql.js';

export const joinGo = (stmts) => stmts.filter(Boolean).join('\nGO\n');
export const withUse = (db, sql) => `USE ${qn(db)}\nGO\n${sql}`;
const kb = (mb) => Math.round(Number(mb) * 1024);
const upper = (s) => String(s).toUpperCase();
const ident = (s) => { if (!/^[A-Za-z0-9_]+$/.test(String(s))) throw new Error(`Identificador inválido: ${s}`); return s; };

// ---------------------------------------------------------------------------------------------
// Arquivos de banco
// ponytail: file = {name, type:'ROWS'|'LOG', filegroup, sizeMB, growthMode:'none'|'mb'|'percent', growth, maxMB:null=ilimitado, path, fileName}
// ---------------------------------------------------------------------------------------------
export const growthClause = (f) => 'FILEGROWTH = ' + (f.growthMode === 'none' || !Number(f.growth) ? '0' : f.growthMode === 'percent' ? `${Number(f.growth)}%` : `${kb(f.growth)}KB`);
export const maxClause = (f) => 'MAXSIZE = ' + (f.maxMB == null || f.maxMB === '' ? 'UNLIMITED' : Number(f.maxMB) === 2097152 ? '2048GB' : `${kb(f.maxMB)}KB`);
export const joinPath = (dir, name) => { const d = String(dir || ''); const sep = d.includes('\\') || /^[A-Za-z]:/.test(d) ? '\\' : '/'; return d ? (/[\\/]$/.test(d) ? d : d + sep) + name : name; };
export const fileFullName = (f) => f.fileName && /[\\/]/.test(f.fileName) ? f.fileName : joinPath(f.path, f.fileName || '');

function fileSpec(f) {
  return `( NAME = ${qs(f.name)}, FILENAME = ${qs(fileFullName(f))} , SIZE = ${kb(f.sizeMB)}KB , ${maxClause(f)}, ${growthClause(f)} )`;
}

/** CREATE DATABASE no formato do SSMS. filegroups: [{name, default}] (PRIMARY implícito). */
export function createDatabaseSql({ name, containment = 'NONE', collation = '', files = [], filegroups = [] }) {
  if (!String(name || '').trim()) throw new Error('Informe o nome do banco de dados.');
  const data = files.filter((f) => f.type !== 'LOG');
  const logs = files.filter((f) => f.type === 'LOG');
  if (!data.length) throw new Error('O banco de dados precisa de ao menos um arquivo de dados.');
  const lines = [`CREATE DATABASE ${qn(name)}`, ` CONTAINMENT = ${upper(containment)}`];
  const groups = [{ name: 'PRIMARY' }, ...filegroups.filter((g) => upper(g.name) !== 'PRIMARY')];
  const blocks = [];
  for (const g of groups) {
    const fs = data.filter((f) => upper(f.filegroup || 'PRIMARY') === upper(g.name));
    if (!fs.length) continue;
    const head = upper(g.name) === 'PRIMARY' ? ' ON  PRIMARY ' : ` FILEGROUP ${qn(g.name)}${g.default ? ' DEFAULT' : ''} `;
    blocks.push(head + '\n' + fs.map(fileSpec).join(',\n'));
  }
  lines.push(blocks.join(',\n'));
  if (logs.length) lines.push(' LOG ON \n' + logs.map(fileSpec).join(',\n'));
  if (collation) lines.push(' COLLATE ' + ident(collation));
  return lines.join('\n');
}

export const modifyFileSql = (db, name, p) => {
  const out = [];
  const one = (body) => out.push(`ALTER DATABASE ${qn(db)} MODIFY FILE ( NAME = ${qs(name)}, ${body} )`);
  if (p.sizeMB != null) one(`SIZE = ${kb(p.sizeMB)}KB`);
  if (p.maxMB !== undefined) one(maxClause(p));
  if (p.growthMode !== undefined || p.growth !== undefined) one(growthClause(p));
  if (p.newName) one(`NEWNAME = ${qs(p.newName)}`);
  return out;
};
export const addFileSql = (db, f) =>
  `ALTER DATABASE ${qn(db)} ADD ${f.type === 'LOG' ? 'LOG ' : ''}FILE ${fileSpec(f)}` + (f.type === 'LOG' ? '' : ` TO FILEGROUP ${qn(f.filegroup || 'PRIMARY')}`);
export const removeFileSql = (db, name) => `ALTER DATABASE ${qn(db)} REMOVE FILE ${qn(name)}`;
export const addFilegroupSql = (db, name) => `ALTER DATABASE ${qn(db)} ADD FILEGROUP ${qn(name)}`;
export const removeFilegroupSql = (db, name) => `ALTER DATABASE ${qn(db)} REMOVE FILEGROUP ${qn(name)}`;
export const modifyFilegroupSql = (db, name, { readOnly, isDefault }) => {
  const out = [];
  if (isDefault) out.push(`ALTER DATABASE ${qn(db)} MODIFY FILEGROUP ${qn(name)} DEFAULT`);
  if (readOnly !== undefined) out.push(`ALTER DATABASE ${qn(db)} MODIFY FILEGROUP ${qn(name)} ${readOnly ? 'READONLY' : 'READWRITE'}`);
  return out;
};

// ---------------------------------------------------------------------------------------------
// Opções do banco (página Opções / grade de opções do Novo Banco)
// kind: 'bool' (ON/OFF) | 'enum' | 'special' ; col = coluna de sys.databases
// ---------------------------------------------------------------------------------------------
const B = (key, label, set, col, cat = 'Automático') => ({ key, label, set, col, kind: 'bool', cat });
export const DB_OPTIONS = [
  B('autoClose', 'Fechar automaticamente', 'AUTO_CLOSE', 'is_auto_close_on'),
  B('autoCreateStats', 'Criar estatísticas automaticamente', 'AUTO_CREATE_STATISTICS', 'is_auto_create_stats_on'),
  B('autoShrink', 'Reduzir automaticamente', 'AUTO_SHRINK', 'is_auto_shrink_on'),
  B('autoUpdateStats', 'Atualizar estatísticas automaticamente', 'AUTO_UPDATE_STATISTICS', 'is_auto_update_stats_on'),
  B('autoUpdateStatsAsync', 'Atualizar estatísticas de forma assíncrona automaticamente', 'AUTO_UPDATE_STATISTICS_ASYNC', 'is_auto_update_stats_async_on'),
  { key: 'cursorCloseOnCommit', label: 'Fechar cursor ao confirmar habilitado', set: 'CURSOR_CLOSE_ON_COMMIT', col: 'is_cursor_close_on_commit_on', kind: 'bool', cat: 'Cursor' },
  { key: 'cursorDefault', label: 'Cursor padrão', set: 'CURSOR_DEFAULT', col: 'is_local_cursor_default', kind: 'enum', values: [['GLOBAL', 'GLOBAL'], ['LOCAL', 'LOCAL']], cat: 'Cursor', fromRow: (v) => (isOn(v) ? 'LOCAL' : 'GLOBAL') },
  B('ansiNullDefault', 'Padrão ANSI NULL', 'ANSI_NULL_DEFAULT', 'is_ansi_null_default_on', 'Diversos'),
  B('ansiNulls', 'ANSI NULLS habilitado', 'ANSI_NULLS', 'is_ansi_nulls_on', 'Diversos'),
  B('ansiPadding', 'ANSI Padding habilitado', 'ANSI_PADDING', 'is_ansi_padding_on', 'Diversos'),
  B('ansiWarnings', 'ANSI Warnings habilitado', 'ANSI_WARNINGS', 'is_ansi_warnings_on', 'Diversos'),
  B('arithAbort', 'Arithmetic Abort habilitado', 'ARITHABORT', 'is_arithabort_on', 'Diversos'),
  B('concatNull', 'Concatenar nulo produz nulo', 'CONCAT_NULL_YIELDS_NULL', 'is_concat_null_yields_null_on', 'Diversos'),
  B('dbChaining', 'Encadeamento de propriedade entre bancos habilitado', 'DB_CHAINING', 'is_db_chaining_on', 'Diversos'),
  B('dateCorrelation', 'Otimização de correlação de data habilitada', 'DATE_CORRELATION_OPTIMIZATION', 'is_date_correlation_on', 'Diversos'),
  { key: 'delayedDurability', label: 'Durabilidade atrasada', set: 'DELAYED_DURABILITY', col: 'delayed_durability_desc', kind: 'enum', values: [['DISABLED', 'Disabled'], ['ALLOWED', 'Allowed'], ['FORCED', 'Forced']], cat: 'Diversos', eq: true },
  B('numericRoundAbort', 'Numeric Round-Abort', 'NUMERIC_ROUNDABORT', 'is_numeric_roundabort_on', 'Diversos'),
  { key: 'parameterization', label: 'Parametrização', set: 'PARAMETERIZATION', col: 'is_parameterization_forced', kind: 'enum', values: [['SIMPLE', 'Simple'], ['FORCED', 'Forced']], cat: 'Diversos', fromRow: (v) => (isOn(v) ? 'FORCED' : 'SIMPLE') },
  B('quotedId', 'Identificadores entre aspas habilitados', 'QUOTED_IDENTIFIER', 'is_quoted_identifier_on', 'Diversos'),
  B('recursiveTriggers', 'Gatilhos recursivos habilitados', 'RECURSIVE_TRIGGERS', 'is_recursive_triggers_on', 'Diversos'),
  B('trustworthy', 'Confiável', 'TRUSTWORTHY', 'is_trustworthy_on', 'Diversos'),
  B('rcsi', 'Read Committed Snapshot ativado', 'READ_COMMITTED_SNAPSHOT', 'is_read_committed_snapshot_on', 'Diversos'),
  { key: 'snapshotIso', label: 'Permitir isolamento de instantâneo', set: 'ALLOW_SNAPSHOT_ISOLATION', col: 'snapshot_isolation_state_desc', kind: 'bool', cat: 'Diversos', fromRow: (v) => (/^ON|IN_TRANSITION_TO_ON/i.test(String(v)) ? 'ON' : 'OFF') },
  { key: 'pageVerify', label: 'Nível de verificação de página', set: 'PAGE_VERIFY', col: 'page_verify_option_desc', kind: 'enum', values: [['CHECKSUM', 'CHECKSUM'], ['TORN_PAGE_DETECTION', 'TORN_PAGE_DETECTION'], ['NONE', 'NONE']], cat: 'Recuperação' },
  { key: 'targetRecovery', label: 'Tempo de recuperação de destino (segundos)', set: 'TARGET_RECOVERY_TIME', col: 'target_recovery_time_in_seconds', kind: 'number', cat: 'Recuperação' },
  { key: 'readOnly', label: 'Banco de dados somente leitura', set: 'READ_ONLY', col: 'is_read_only', kind: 'special', cat: 'Estado' },
  { key: 'userAccess', label: 'Restringir acesso', set: '', col: 'user_access_desc', kind: 'enum', values: [['MULTI_USER', 'MULTI_USER'], ['SINGLE_USER', 'SINGLE_USER'], ['RESTRICTED_USER', 'RESTRICTED_USER']], cat: 'Estado' },
];
export const isOn = (v) => v === true || v === 1 || /^(1|on|true)$/i.test(String(v ?? ''));
export const OPTION_BY_KEY = Object.fromEntries(DB_OPTIONS.map((o) => [o.key, o]));

/** Linha de sys.databases → {chave: valor normalizado}. */
export function optionsFromRow(row) {
  const out = {};
  for (const o of DB_OPTIONS) {
    const v = row[o.col];
    if (v == null) continue;
    out[o.key] = o.fromRow ? o.fromRow(v) : o.kind === 'bool' ? (isOn(v) ? 'ON' : 'OFF') : o.kind === 'special' ? isOn(v) : o.kind === 'number' ? Number(v) : upper(v);
  }
  return out;
}

function optionClause(o, v) {
  if (o.key === 'readOnly') return v ? 'READ_ONLY' : 'READ_WRITE';
  if (o.key === 'userAccess') return ident(v);
  if (o.kind === 'bool') return `${o.set} ${v === 'ON' || v === true ? 'ON' : 'OFF'}`;
  if (o.kind === 'number') return `${o.set} = ${Math.max(0, Math.floor(Number(v)))} SECONDS`;
  return `${o.set}${o.eq ? ' =' : ''} ${ident(v)}`;
}

/** Instruções ALTER DATABASE SET só do que mudou. extra: {recovery, compat, state}. */
export function alterOptionsSql(db, cur, want) {
  const out = [];
  const set = (clause, tail = 'WITH NO_WAIT') => out.push(`ALTER DATABASE ${qn(db)} SET ${clause} ${tail}`);
  if (want.collation && want.collation !== cur.collation) out.push(`ALTER DATABASE ${qn(db)} COLLATE ${ident(want.collation)}`);
  if (want.recovery && want.recovery !== cur.recovery) set(`RECOVERY ${ident(want.recovery)}`, '');
  if (want.compat && Number(want.compat) !== Number(cur.compat)) set(`COMPATIBILITY_LEVEL = ${Number(want.compat)}`, '');
  for (const o of DB_OPTIONS) {
    if (o.key === 'userAccess' || o.key === 'readOnly' || want[o.key] === undefined || want[o.key] === cur[o.key]) continue;
    set(optionClause(o, want[o.key]));
  }
  if (want.readOnly !== undefined && want.readOnly !== cur.readOnly) set(optionClause(OPTION_BY_KEY.readOnly, want.readOnly), 'WITH ROLLBACK IMMEDIATE');
  if (want.userAccess && want.userAccess !== cur.userAccess) set(ident(want.userAccess), 'WITH ROLLBACK IMMEDIATE');
  if (want.state && want.state !== cur.state) set(ident(want.state), want.state === 'OFFLINE' ? 'WITH ROLLBACK IMMEDIATE' : '');
  return out.map((s) => s.trimEnd());
}

// ---------------------------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------------------------
const dest = (d) => (d.kind === 'device' ? qn(d.value) : `DISK = ${qs(d.value)}`);
export const fromClause = (list) => list.map(dest).join(',\n  ');
export const BACKUP_TYPES = { full: 'Completo', diff: 'Diferencial', log: 'Log de Transações' };
export const defaultBackupName = (db, type) => `${db}-${{ full: 'Full Database', diff: 'Differential Database', log: 'Transaction Log' }[type] || 'Full Database'} Backup`;
const pad = (n) => String(n).padStart(2, '0');
export const stamp = (d = new Date()) => `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}_${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}`;
export const defaultBackupFile = (dir, db, type, d = new Date()) => joinPath(dir, `${db}_${stamp(d)}.${type === 'log' ? 'trn' : 'bak'}`);

/** BACKUP DATABASE|LOG no formato do SSMS. */
export function backupSql(o) {
  const dests = (o.destinations || []).filter((d) => d.value);
  if (!dests.length) throw new Error('Adicione ao menos um destino de backup.');
  const w = [];
  if (o.type === 'diff') w.push('DIFFERENTIAL');
  if (o.copyOnly) w.push('COPY_ONLY');
  w.push(o.format ? 'FORMAT' : 'NOFORMAT', o.init ? 'INIT' : 'NOINIT');
  if (o.mediaName) w.push(`MEDIANAME = ${qs(o.mediaName)}`);
  if (o.mediaDescription) w.push(`MEDIADESCRIPTION = ${qs(o.mediaDescription)}`);
  if (o.name) w.push(`NAME = ${qs(o.name)}`);
  if (o.description) w.push(`DESCRIPTION = ${qs(o.description)}`);
  if (o.expireDays) w.push(`RETAINDAYS = ${Math.max(0, Math.floor(Number(o.expireDays)))}`);
  else if (o.expireDate) w.push(`EXPIREDATE = ${qs(o.expireDate)}`);
  w.push(o.checkExpiry ? 'NOSKIP' : 'SKIP', 'NOREWIND', 'NOUNLOAD');
  if (o.compression === 'on') w.push('COMPRESSION'); else if (o.compression === 'off') w.push('NO_COMPRESSION');
  if (o.checksum) w.push('CHECKSUM');
  w.push(o.continueOnError ? 'CONTINUE_AFTER_ERROR' : 'STOP_ON_ERROR');
  if (o.type === 'log' && o.logAction === 'tail') w.push('NO_TRUNCATE');
  if (o.type === 'log' && o.logAction === 'norecovery') w.push('NORECOVERY');
  if (o.encryption?.cert) w.push(`ENCRYPTION (ALGORITHM = ${ident(o.encryption.algorithm || 'AES_256')}, SERVER CERTIFICATE = ${qn(o.encryption.cert)})`);
  w.push(`STATS = ${o.stats ?? 10}`);
  const files = o.component === 'files' && o.files?.length ? ' ' + o.files.map((f) => `FILE = ${qs(f)}`).join(', ') : '';
  return `BACKUP ${o.type === 'log' ? 'LOG' : 'DATABASE'} ${qn(o.db)}${files}\nTO  ${fromClause(dests)}\nWITH ${w.join(', ')}`;
}

export const headerOnlySql = (src) => `RESTORE HEADERONLY FROM ${fromClause(src)}`;
export const fileListOnlySql = (src, file = 1) => `RESTORE FILELISTONLY FROM ${fromClause(src)} WITH FILE = ${Number(file)}`;
export const labelOnlySql = (src) => `RESTORE LABELONLY FROM ${fromClause(src)}`;
export const verifyOnlySql = (src, file, checksum) => `RESTORE VERIFYONLY FROM ${fromClause(src)} WITH ${file ? `FILE = ${Number(file)}, ` : ''}${checksum ? 'CHECKSUM, ' : ''}NOUNLOAD, NOREWIND`;
/** Verificação dinâmica (script): a posição do conjunto vem do msdb, como o SSMS faz. */
export const verifyScript = (db, src) => [
  'DECLARE @backupSetId AS int',
  `SELECT @backupSetId = position FROM msdb..backupset WHERE database_name = ${qs(db)} AND backup_set_id = (SELECT MAX(backup_set_id) FROM msdb..backupset WHERE database_name = ${qs(db)})`,
  `IF @backupSetId IS NULL BEGIN RAISERROR(N'Falha na verificação. Informações de backup do banco de dados ''${String(db).replace(/'/g, "''''")}'' não encontradas.', 16, 1) END`,
  `DECLARE @vsql AS nvarchar(max) = N'RESTORE VERIFYONLY FROM ${fromClause(src).replace(/'/g, "''")} WITH FILE = ' + CAST(@backupSetId AS nvarchar(10)) + N', NOUNLOAD, NOREWIND'`,
  'EXEC (@vsql)',
].join('\n');

// ---------------------------------------------------------------------------------------------
// Restauração
// ---------------------------------------------------------------------------------------------
export const BACKUP_KIND = { D: 'Banco de Dados', I: 'Diferencial', L: 'Log de Transações', F: 'Arquivo', G: 'Diferencial de arquivo', P: 'Parcial', Q: 'Diferencial parcial' };
export const HEADER_TYPE = { 1: 'D', 2: 'L', 4: 'F', 5: 'I', 6: 'G', 7: 'P', 8: 'Q' };

/** RESTORE DATABASE|LOG. o: {db, source:[{kind,value}], file, isLog, moves:[{logical,physical}], replace, keepReplication,
 *  restricted, recovery:'RECOVERY'|'NORECOVERY'|'STANDBY', standbyFile, stopAt, checksum, stats} */
export function restoreSql(o) {
  const w = [];
  if (o.file) w.push(`FILE = ${Number(o.file)}`);
  for (const m of o.moves || []) w.push(`MOVE ${qs(m.logical)} TO ${qs(m.physical)}`);
  if (o.recovery === 'STANDBY') w.push(`STANDBY = ${qs(o.standbyFile || '')}`); else w.push(o.recovery === 'NORECOVERY' ? 'NORECOVERY' : 'RECOVERY');
  if (o.replace) w.push('REPLACE');
  if (o.keepReplication) w.push('KEEP_REPLICATION');
  if (o.restricted) w.push('RESTRICTED_USER');
  if (o.checksum) w.push('CHECKSUM');
  if (o.stopAt) w.push(`STOPAT = ${qs(o.stopAt)}`);
  w.push('NOUNLOAD', `STATS = ${o.stats ?? 5}`);
  return `RESTORE ${o.isLog ? 'LOG' : 'DATABASE'} ${qn(o.db)} FROM ${fromClause(o.source)}\nWITH ${w.join(', ')}`;
}

/** Linha de HEADERONLY → conjunto de backup normalizado. */
export function setFromHeader(r, source, idPrefix = 'h') {
  const t = HEADER_TYPE[Number(r.BackupType)] || 'D';
  return {
    id: `${idPrefix}:${source.map((d) => d.value).join('|')}:${r.Position}`, source, position: Number(r.Position), type: t, name: r.BackupName || '', dbName: r.DatabaseName, server: r.ServerName,
    start: String(r.BackupStartDate ?? ''), finish: String(r.BackupFinishDate ?? ''), size: Number(r.BackupSize) || 0, user: r.UserName || '', firstLsn: r.FirstLSN, lastLsn: r.LastLSN,
    checkpointLsn: r.CheckpointLSN, dbBackupLsn: r.DatabaseBackupLSN, diffBaseLsn: r.DifferentialBaseLSN, copyOnly: Number(r.IsCopyOnly) === 1, recovery: r.RecoveryModel,
  };
}


const lsn = (v) => { try { return BigInt(String(v ?? '').trim() || 0); } catch { return 0n; } };
/** sets: [{id,type,start,firstLsn,lastLsn,checkpointLsn,dbBackupLsn,diffBaseLsn,copyOnly}] → ids na ordem de restauração
 *  (último Completo + último Diferencial dele + logs seguintes). */
export function pickRestoreChain(sets) {
  const byStart = (a, b) => String(a.start).localeCompare(String(b.start));
  const fulls = sets.filter((s) => s.type === 'D').sort(byStart);
  const full = fulls[fulls.length - 1];
  if (!full) return [];
  const chain = [full];
  const diffs = sets.filter((s) => s.type === 'I' && !s.copyOnly && String(s.start) >= String(full.start)
    && (!s.dbBackupLsn && !s.diffBaseLsn ? true : lsn(s.dbBackupLsn) === lsn(full.checkpointLsn) || lsn(s.diffBaseLsn) === lsn(full.checkpointLsn))).sort(byStart);
  if (diffs.length) chain.push(diffs[diffs.length - 1]);
  const last = chain[chain.length - 1];
  const logs = sets.filter((s) => s.type === 'L' && String(s.start) > String(last.start)).sort((a, b) => (lsn(a.firstLsn) < lsn(b.firstLsn) ? -1 : lsn(a.firstLsn) > lsn(b.firstLsn) ? 1 : byStart(a, b)));
  return [...chain, ...logs].map((s) => s.id);
}

/** Instruções da cadeia: cada item de sets → {sql, label}. opts: restoreSql sem source/file/isLog. */
export function restoreChain(sets, opts) {
  const order = { D: 0, F: 0, P: 0, I: 1, G: 1, Q: 1, L: 2 };
  const list = [...sets].sort((a, b) => order[a.type] - order[b.type] || String(a.start).localeCompare(String(b.start)));
  return list.map((s, i) => ({
    set: s,
    sql: restoreSql({
      ...opts, source: s.source, file: s.position, isLog: s.type === 'L',
      moves: i === 0 ? opts.moves : [], replace: i === 0 && opts.replace, keepReplication: i === 0 && opts.keepReplication, restricted: i === 0 && opts.restricted,
      recovery: i === list.length - 1 ? opts.recovery : 'NORECOVERY', stopAt: s.type === 'L' ? opts.stopAt : null,
    }),
  }));
}

// ---------------------------------------------------------------------------------------------
// Anexar / desanexar / offline / reduzir / excluir / dispositivos
// ---------------------------------------------------------------------------------------------
export function attachSql({ name, files, owner }) {
  if (!files?.length) throw new Error('Informe o arquivo .mdf.');
  const sql = `CREATE DATABASE ${qn(name)} ON ${files.map((f) => `(FILENAME = ${qs(f)})`).join(', ')} FOR ATTACH`;
  return owner ? [sql, `ALTER AUTHORIZATION ON DATABASE::${qn(name)} TO ${qn(owner)}`] : [sql];
}
export const detachSql = (db, { skipChecks = true, keepFullText = true } = {}) =>
  `EXEC master.dbo.sp_detach_db @dbname = ${qs(db)}, @skipchecks = ${qs(skipChecks ? 'true' : 'false')}, @keepfulltextindexfile = ${qs(keepFullText ? 'true' : 'false')}`;
export const offlineSql = (db, dropConn = true) => `ALTER DATABASE ${qn(db)} SET OFFLINE${dropConn ? ' WITH ROLLBACK IMMEDIATE' : ''}`;
export const onlineSql = (db) => `ALTER DATABASE ${qn(db)} SET ONLINE`;
export const shrinkDatabaseSql = (db, { mode = 'reorganize', freePct = 0 } = {}) =>
  mode === 'truncate' ? `DBCC SHRINKDATABASE(${qs(db)}, TRUNCATEONLY)` : `DBCC SHRINKDATABASE(${qs(db)}, ${Math.min(99, Math.max(0, Math.floor(Number(freePct) || 0)))})`;
export const shrinkFileSql = (file, { mode = 'reorganize', targetMB = 0 } = {}) =>
  mode === 'truncate' ? `DBCC SHRINKFILE (${qs(file)}, 0, TRUNCATEONLY)` : mode === 'empty' ? `DBCC SHRINKFILE (${qs(file)}, EMPTYFILE)` : `DBCC SHRINKFILE (${qs(file)}, ${Math.max(0, Math.floor(Number(targetMB) || 0))})`;
export const checkDbSql = (db) => `DBCC CHECKDB (${qs(db)})`;
export function deleteDatabaseStatements(db, { history = true, closeConnections = true } = {}) {
  const out = [];
  if (history) out.push(`EXEC msdb.dbo.sp_delete_database_backuphistory @database_name = ${qs(db)}`);
  if (closeConnections) out.push(`ALTER DATABASE ${qn(db)} SET SINGLE_USER WITH ROLLBACK IMMEDIATE`);
  out.push(`DROP DATABASE ${qn(db)}`);
  return out;
}
export const addDeviceSql = (name, path) => `EXEC master.dbo.sp_addumpdevice @devtype = N'disk', @logicalname = ${qs(name)}, @physicalname = ${qs(path)}`;
export const dropDeviceSql = (name) => `EXEC master.dbo.sp_dropdevice @logicalname = ${qs(name)}`;
export const changeOwnerSql = (db, owner) => `ALTER AUTHORIZATION ON DATABASE::${qn(db)} TO ${qn(owner)}`;

// ---------------------------------------------------------------------------------------------
// Permissões de banco e propriedades estendidas
// ---------------------------------------------------------------------------------------------
export const DB_PERMISSIONS = ['ALTER', 'ALTER ANY ROLE', 'ALTER ANY SCHEMA', 'ALTER ANY USER', 'BACKUP DATABASE', 'BACKUP LOG', 'CONNECT', 'CONTROL',
  'CREATE FUNCTION', 'CREATE PROCEDURE', 'CREATE ROLE', 'CREATE SCHEMA', 'CREATE TABLE', 'CREATE VIEW', 'DELETE', 'EXECUTE', 'INSERT', 'REFERENCES',
  'SELECT', 'TAKE OWNERSHIP', 'UPDATE', 'VIEW DATABASE STATE', 'VIEW DEFINITION'];
/** state_desc → 'GRANT' | 'WITH_GRANT' | 'DENY' | null */
export const permState = (desc) => ({ GRANT: 'GRANT', GRANT_WITH_GRANT_OPTION: 'WITH_GRANT', DENY: 'DENY' }[upper(desc || '')] || null);
/** before/after: {PERMISSÃO: estado}. */
export function permissionStatements(principal, before, after) {
  const out = [], who = qn(principal);
  for (const p of DB_PERMISSIONS) {
    const a = before[p] || null, b = after[p] || null;
    if (a === b) continue;
    const cascade = a === 'WITH_GRANT' ? ' CASCADE' : '';
    if (!b) out.push(`REVOKE ${p} FROM ${who}${cascade}`);
    else if (b === 'DENY') out.push(`DENY ${p} TO ${who}${cascade}`);
    else if (b === 'WITH_GRANT') out.push(`GRANT ${p} TO ${who} WITH GRANT OPTION`);
    else { if (a === 'WITH_GRANT') out.push(`REVOKE GRANT OPTION FOR ${p} FROM ${who} CASCADE`); out.push(`GRANT ${p} TO ${who}`); }
  }
  return out;
}
/** before/after: [{name, value}] → sp_add/update/dropextendedproperty (nível de banco). */
export function extPropStatements(before, after) {
  const out = [], old = new Map(before.map((p) => [p.name, p.value]));
  const seen = new Set();
  for (const p of after) {
    if (!String(p.name || '').trim()) continue;
    seen.add(p.name);
    if (!old.has(p.name)) out.push(`EXEC sys.sp_addextendedproperty @name = ${qs(p.name)}, @value = ${qs(p.value ?? '')}`);
    else if ((old.get(p.name) ?? '') !== (p.value ?? '')) out.push(`EXEC sys.sp_updateextendedproperty @name = ${qs(p.name)}, @value = ${qs(p.value ?? '')}`);
  }
  for (const n of old.keys()) if (!seen.has(n)) out.push(`EXEC sys.sp_dropextendedproperty @name = ${qs(n)}`);
  return out;
}
