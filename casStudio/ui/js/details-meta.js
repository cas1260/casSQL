// Parte pura (sem DOM) dos Detalhes do Pesquisador de Objetos: colunas, ordenação, pesquisa, caminho.
import { qn, qs } from './sql.js';
import { likeEscape } from './explorer-meta.js';

/** 2026-12-01 18:21:41.123 → 01/12/2026 18:21:41 */
export function fmtDate(v) {
  const m = /^(\d{4})-(\d{2})-(\d{2})(?:[ T](\d{2}:\d{2}:\d{2}))?/.exec(String(v ?? ''));
  return m ? `${m[3]}/${m[2]}/${m[1]}${m[4] ? ' ' + m[4] : ''}` : (v == null ? '' : String(v));
}

export function fmtKb(kb) {
  if (kb == null || kb === '' || isNaN(Number(kb))) return '';
  const n = Number(kb);
  return n >= 1024 ? (n / 1024).toLocaleString('pt-BR', { minimumFractionDigits: 2, maximumFractionDigits: 2, useGrouping: false }) + ' MB' : n + ' KB';
}

const OBJECT_ITEMS = new Set(['table', 'view', 'synonym', 'procedure', 'function', 'sequence', 'rule', 'default']);

/** Colunas (como o SSMS) conforme o item mostrado. get(desc) → valor de exibição; sort(desc) → valor de ordenação. */
export function columnsFor(folder, kind) {
  const name = { key: 'name', title: 'Nome', width: 260, get: (d) => d.label, sort: (d) => String(d.label).toLowerCase() };
  const schema = { key: 'schema', title: 'Esquema', width: 110, get: (d) => d.schema || '' };
  const created = { key: 'created', title: 'Data de Criação', width: 150, get: (d) => fmtDate(d.extra?.create_date ?? d.extra?.date_created), sort: (d) => String(d.extra?.create_date ?? d.extra?.date_created ?? '') };
  const policy = { key: 'policy', title: 'Policy Health State', width: 130, get: () => '' };
  const nameOnly = { key: 'name', title: 'Nome', width: 260, get: (d) => d.label, sort: (d) => String(d.label).toLowerCase() };
  if (folder === 'databases' || folder === 'databases-system' || folder === 'snapshots') {
    const dbName = (d) => (d.kind === 'database' ? d.name : d.label);
    return [{ ...name, get: dbName, sort: (d) => String(dbName(d)).toLowerCase() }, policy, { key: 'recovery', title: 'Modelo de Recuperação', width: 140, get: (d) => d.extra?.recovery_model_desc || '' },
      { key: 'size', title: 'Tamanho', width: 100, num: true, get: (d) => fmtKb(d.size_kb), sort: (d) => Number(d.size_kb ?? -1) },
      { key: 'free', title: 'Espaço Disponível', width: 120, num: true, get: (d) => fmtKb(d.free_kb), sort: (d) => Number(d.free_kb ?? -1) },
      { key: 'state', title: 'Status', width: 90, get: (d) => d.extra?.state_desc || '' }, { key: 'owner', title: 'Proprietário', width: 110, get: (d) => d.extra?.owner || '' }, created];
  }
  if (folder === 'tables' || folder === 'tables-system' || kind === 'table') {
    return [name, schema, created, policy, { key: 'rows', title: 'Linhas', width: 100, num: true, get: (d) => (d.rows == null ? '' : String(d.rows)), sort: (d) => Number(d.rows ?? -1) },
      { key: 'used', title: 'Espaço Usado', width: 110, num: true, get: (d) => fmtKb(d.used_kb), sort: (d) => Number(d.used_kb ?? -1) }];
  }
  if (OBJECT_ITEMS.has(kind) || (folder && /^(views|procedures|functions|synonyms|sequences|rules|defaults)/.test(folder))) return [name, schema, created, policy];
  if (folder === 'logins') return [nameOnly, { key: 'type', title: 'Tipo', width: 130, get: (d) => d.extra?.type_desc || '' }, { key: 'dis', title: 'Desabilitado', width: 90, get: (d) => (d.disabled ? 'Sim' : 'Não') }, created];
  if (folder === 'users') return [nameOnly, { key: 'type', title: 'Tipo', width: 130, get: (d) => d.extra?.type_desc || '' }, created];
  if (folder === 'jobs') return [nameOnly, { key: 'en', title: 'Habilitado', width: 90, get: (d) => (d.disabled ? 'Não' : 'Sim') }, created];
  if (folder === 'columns' || folder === 'parameters') return [nameOnly];
  return [nameOnly, { key: 'kind', title: 'Tipo', width: 160, get: (d) => d.extra?.type_desc || d.extra?.product || '' }];
}

/** items: [{d, sel}] → cópia ordenada pela coluna (pastas primeiro, como o SSMS). */
export function sortRows(items, col, dir = 1) {
  const key = col.sort || ((d) => String(col.get(d) ?? '').toLowerCase());
  return [...items].sort((a, b) => {
    const fa = a.d.kind === 'folder' ? 0 : 1, fb = b.d.kind === 'folder' ? 0 : 1;
    if (fa !== fb) return fa - fb;
    const x = key(a.d), y = key(b.d);
    const c = typeof x === 'number' && typeof y === 'number' ? x - y : String(x).localeCompare(String(y), 'pt-BR', { numeric: true, sensitivity: 'base' });
    return c * dir;
  });
}

/** Texto digitado em Pesquisar → padrão LIKE (só % é curinga; sem % procura por "contém"). */
export function searchPattern(text) {
  const t = String(text ?? '').trim();
  if (!t) return null;
  const esc = likeEscape(t).replace(/\\%/g, '%');
  return t.includes('%') ? esc : `%${esc}%`;
}

export const SEARCH_TYPES = ['U', 'V', 'P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT', 'AF', 'SN', 'SO'];
export const TYPE_TO_KIND = { U: 'table', V: 'view', P: 'procedure', PC: 'procedure', FN: 'function', IF: 'function', TF: 'function', FS: 'function', FT: 'function', AF: 'function', SN: 'synonym', SO: 'sequence' };

export function searchObjectsSql(db, pattern, limit = 500) {
  const D = qn(db);
  return `SELECT TOP (${Math.max(1, Math.min(5000, Number(limit) | 0))}) ${qs(db)} AS db, s.name AS [schema], o.name, o.type, o.create_date FROM ${D}.sys.objects o `
    + `JOIN ${D}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0 AND o.parent_object_id = 0 AND o.type IN (${SEARCH_TYPES.map(qs).join(', ')}) `
    + `AND o.name LIKE ${qs(pattern)} ESCAPE N'\\' ORDER BY s.name, o.name`;
}
export const searchDatabasesSql = (pattern) => `SELECT d.name, d.state_desc, d.create_date FROM sys.databases d WHERE d.name LIKE ${qs(pattern)} ESCAPE N'\\' ORDER BY d.name`;

export const sqlDbSizes = () => 'SELECT database_id, SUM(CAST(size AS bigint)) * 8 AS kb FROM sys.master_files GROUP BY database_id';
export const sqlDbUsed = (db) => `SELECT SUM(used_page_count) * 8 AS kb FROM ${qn(db)}.sys.dm_db_partition_stats`;

/** Contexto de carregamento (explorer-load.childrenOf) a partir de uma seleção do Pesquisador. */
export function ctxFromSelection(sel) {
  if (!sel) return null;
  const folder = sel.kind === 'databases' ? 'databases' : sel.folder || undefined;
  return { server: sel.server, db: sel.db || undefined, kind: sel.kind === 'databases' ? 'folder' : sel.kind, folder, schema: sel.schema ?? undefined, name: sel.name ?? undefined, parentName: sel.parentName ?? undefined };
}

/** Descritor filho (explorer-load) → seleção compatível com getSelection(). */
export function selectionFromDesc(parentCtx, d) {
  let schema = d.schema ?? null, parentName = d.parentName ?? null;
  if (d.kind === 'folder' && ['table', 'view', 'procedure', 'function'].includes(parentCtx.kind)) { schema = parentCtx.schema; parentName = parentCtx.name; }
  if (d.kind === 'folder' && parentCtx.kind === 'folder' && parentCtx.parentName) { schema = parentCtx.schema; parentName = parentCtx.parentName; }
  const db = d.kind === 'database' ? d.db : parentCtx.db;
  return { server: parentCtx.server, db: db || null, kind: d.kind, folder: d.folder || null, schema, name: d.name ?? null, parentName, objectType: d.objectType || null,
    label: d.label, extra: d.extra || null, system: !!d.system, disabled: !!d.disabled, node: null, expandable: !!d.expandable };
}

export function childCtx(sel) {
  const c = ctxFromSelection(sel);
  if (sel.kind === 'folder') { c.kind = 'folder'; }
  return c;
}
