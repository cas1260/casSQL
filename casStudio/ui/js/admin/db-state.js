// Leitura do estado de um banco e conferência do que o servidor aplicou. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { qs, qn } from '../sql.js';
import * as S from './db-sql.js';
import { fileFromRow } from './db-files.js';
import { parseMB } from './db-common.js';

export async function readFiles(s, db) {
  const sel = (from, fg) => `SELECT f.file_id, f.name, f.type_desc, f.size, f.max_size, f.growth, f.is_percent_growth, f.physical_name, ${fg ? 'g.name' : 'NULL'} AS fg
    FROM ${from}`;
  try {
    const rows = await studio.query(s, sel(`${qn(db)}.sys.database_files f LEFT JOIN ${qn(db)}.sys.filegroups g ON g.data_space_id = f.data_space_id ORDER BY f.file_id`, true), { db });
    return rows.map(fileFromRow);
  } catch {
    const rows = await studio.query(s, sel(`sys.master_files f WHERE f.database_id = DB_ID(${qs(db)}) ORDER BY f.file_id`, false), { db: 'master' });
    return rows.map(fileFromRow);
  }
}

export async function readFilegroups(s, db) {
  try {
    const r = await studio.query(s, `SELECT name, is_default, is_read_only FROM ${qn(db)}.sys.filegroups ORDER BY data_space_id`, { db: 'master' });
    return r.map((g) => ({ name: g.name, default: S.isOn(g.is_default), readOnly: S.isOn(g.is_read_only), _orig: { readOnly: S.isOn(g.is_read_only), default: S.isOn(g.is_default) } }));
  } catch { return [{ name: 'PRIMARY', default: true, readOnly: false, _orig: { readOnly: false, default: true } }]; }
}

/** Linha de sys.databases (+ dono) ou null se não existir. */
export async function readDatabaseRow(s, db) {
  const [r] = await studio.query(s, `SELECT d.*, SUSER_SNAME(d.owner_sid) AS owner_name FROM sys.databases d WHERE d.name = ${qs(db)}`, { db: 'master' });
  return r || null;
}

/** Estado editável a partir da linha: {recovery, compat, collation, options, state, userAccess...}. */
export function stateFromRow(r) {
  return { recovery: String(r.recovery_model_desc || 'FULL').toUpperCase(), compat: Number(r.compatibility_level) || 170, collation: r.collation_name || '', options: S.optionsFromRow(r),
    state: String(r.state_desc || 'ONLINE').toUpperCase() };
}

export async function readBackupDates(s, db) {
  const rows = await studio.query(s, `SELECT type, CONVERT(NVARCHAR(19), MAX(backup_finish_date), 120) AS f FROM msdb.dbo.backupset WHERE database_name = ${qs(db)} AND type IN ('D','L') GROUP BY type`, { db: 'master' });
  const by = Object.fromEntries(rows.map((r) => [r.type, r.f]));
  return { full: by.D || null, log: by.L || null };
}

export async function readSize(s, db) {
  try {
    const rs = await studio.queryAll(s, 'EXEC sp_spaceused', { db });
    const r = rs[0]?.[0] || {};
    return { size: parseMB(r.database_size), free: parseMB(r['unallocated space']) };
  } catch { return { size: null, free: null }; }
}

export async function countUsers(s, db) {
  const [r] = await studio.query(s, `SELECT COUNT(*) AS n FROM sys.dm_exec_sessions WHERE database_id = DB_ID(${qs(db)}) AND is_user_process = 1`, { db: 'master' });
  return Number(r?.n || 0);
}

const same = (a, b) => Math.abs(Number(a) - Number(b)) < 0.01;
const fileDesc = (f) => `${f.name} (${f.sizeMB} MB)`;

/** Compara o pedido com o que o servidor tem. Devolve frases do que NÃO foi aplicado (vazio = tudo aplicado). */
export function diffState(want, got, { files = null, gotFiles = null, filegroups = null, gotFilegroups = null } = {}) {
  const out = [];
  if (want.collation && want.collation !== got.collation) out.push(`Ordenação: pedido ${want.collation}, servidor ${got.collation}.`);
  if (want.recovery && want.recovery !== got.recovery) out.push(`Modelo de recuperação: pedido ${want.recovery}, servidor ${got.recovery}.`);
  if (want.compat && Number(want.compat) !== Number(got.compat)) out.push(`Nível de compatibilidade: pedido ${want.compat}, servidor ${got.compat}.`);
  for (const o of S.DB_OPTIONS) {
    const w = want.options?.[o.key];
    if (w === undefined || got.options[o.key] === undefined || w === got.options[o.key]) continue;
    out.push(`${o.label}: pedido ${labelOf(o, w)}, servidor ${labelOf(o, got.options[o.key])}.`);
  }
  if (want.containment && want.containment !== 'NONE' && got.containment === 'NONE') out.push('Tipo de contenção: o servidor manteve Nenhum.');
  if (files && gotFiles) {
    const names = new Set(gotFiles.map((f) => f.name.toLowerCase()));
    const miss = files.filter((f) => !names.has(f.name.toLowerCase()));
    if (miss.length) out.push(`Arquivos pedidos e não presentes no servidor: ${miss.map(fileDesc).join(', ')}. Arquivos do servidor: ${gotFiles.map((f) => `${f.name} (${f.sizeMB} MB)`).join(', ')}.`);
    for (const f of files) {
      const g = gotFiles.find((x) => x.name.toLowerCase() === f.name.toLowerCase());
      if (g && !same(g.sizeMB, f.sizeMB)) out.push(`Arquivo ${f.name}: tamanho pedido ${f.sizeMB} MB, servidor ${g.sizeMB} MB.`);
    }
  }
  if (filegroups && gotFilegroups) {
    const names = new Set(gotFilegroups.map((g) => g.name.toLowerCase()));
    const miss = filegroups.filter((g) => !names.has(g.name.toLowerCase()));
    if (miss.length) out.push(`Grupos de arquivos não criados pelo servidor: ${miss.map((g) => g.name).join(', ')}.`);
  }
  return out;
}

function labelOf(o, v) {
  if (o.kind === 'bool') return v === 'ON' ? 'True' : 'False';
  if (o.key === 'readOnly') return v ? 'True' : 'False';
  return String(v);
}
