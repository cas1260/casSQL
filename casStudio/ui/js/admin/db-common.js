// Utilitários compartilhados dos diálogos de banco de dados. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { h, icon, clear, showDialog, alertBox, errText, simpleTable } from '../ui.js';
import { qn } from '../sql.js';

export const COMPAT_LEVELS = [100, 110, 120, 130, 140, 150, 160, 170];
const COMPAT_NAME = { 100: 'SQL Server 2008', 110: 'SQL Server 2012', 120: 'SQL Server 2014', 130: 'SQL Server 2016', 140: 'SQL Server 2017', 150: 'SQL Server 2019', 160: 'SQL Server 2022', 170: 'SQL Server 2025' };
export const compatOptions = () => COMPAT_LEVELS.map((l) => [String(l), `${COMPAT_NAME[l]} (${l})`]);
export const RECOVERY = [['FULL', 'Completo'], ['BULK_LOGGED', 'Bulk-logged'], ['SIMPLE', 'Simples']];

export const server = (s) => {
  const r = s || studio.servers[0];
  if (!r) throw new Error('Conecte-se a um servidor primeiro.');
  return r;
};
export const isLocal = (s) => ['127.0.0.1', 'localhost', '::1', '.', '(local)', '0.0.0.0'].includes(String(s.host || '').toLowerCase());
export const dirOf = (p) => String(p).replace(/[\\/][^\\/]*$/, '');
export const baseOf = (p) => String(p).split(/[\\/]/).pop();
export const emitDatabases = (s) => studio.emit('objects-changed', { server: s, folder: 'databases' });
export const warn = (text, title = 'cas Management Studio') => alertBox(text, title, 'warning');
export const num = (v, d = 0) => { const n = Number(v); return Number.isFinite(n) ? n : d; };

/** Cria a pasta do arquivo quando o servidor roda nesta máquina (o servidor não cria pastas sozinho: erro 3201). */
export async function ensureLocalDir(s, filePath) {
  if (!isLocal(s)) return;
  try { await api.fsMkdir(dirOf(filePath)); } catch { /* se falhar, o servidor informa o erro real */ }
}

export async function serverDefaults(s) {
  const [r] = await studio.query(s, `SELECT CAST(SERVERPROPERTY('InstanceDefaultDataPath') AS NVARCHAR(400)) AS data_path,
    CAST(SERVERPROPERTY('InstanceDefaultLogPath') AS NVARCHAR(400)) AS log_path,
    CAST(SERVERPROPERTY('InstanceDefaultBackupPath') AS NVARCHAR(400)) AS backup_path,
    CAST(SERVERPROPERTY('Collation') AS NVARCHAR(128)) AS collation`, { db: 'master' });
  return { dataPath: r?.data_path || '', logPath: r?.log_path || r?.data_path || '', backupPath: r?.backup_path || r?.data_path || '', collation: r?.collation || '' };
}

export const listDatabases = (s) => studio.query(s, 'SELECT name, state_desc, recovery_model_desc, user_access_desc, is_read_only FROM sys.databases ORDER BY name', { db: 'master' });
export const SYSTEM_DBS = ['master', 'model', 'msdb', 'tempdb'];

/** steps: (string | {sql, db?, label?})[]. Executa em sequência no banco de cada passo (padrão master: servidor-nível). */
export async function runSteps(s, steps, { onStep, conn } = {}) {
  const messages = [];
  for (let i = 0; i < steps.length; i++) {
    const st = typeof steps[i] === 'string' ? { sql: steps[i] } : steps[i];
    onStep?.(i, steps.length, st);
    try {
      const res = await studio.exec(s, st.sql, { db: st.db || 'master', ...(conn ? { conn } : {}) });
      for (const m of res.messages || []) if (m.kind === 'info' && m.text) messages.push(m.text);
    } catch (e) { e.step = st; throw e; }
  }
  return messages;
}

/** Script T-SQL dos passos, com GO e USE como o SSMS. A consulta nova abre em master. */
export function scriptOf(steps) {
  let cur = null;
  const out = [];
  for (const raw of steps) {
    const st = typeof raw === 'string' ? { sql: raw } : raw;
    const d = st.db || 'master';
    if (d !== cur) { out.push(`USE ${qn(d)}\nGO`); cur = d; }
    out.push(st.sql + '\nGO');
  }
  return out.join('\n');
}

/** Conexão dedicada (transações e leitura em massa sem atrapalhar o Pesquisador de Objetos). */
export async function withConn(s, db, fn) {
  const c = await api.connect({ like: s.conn, database: db || 'master', app_name: 'casStudio' });
  try { return await fn(c.conn); } finally { api.disconnect(c.conn).catch(() => {}); }
}

export const row = (label, control, cls = '') => h('div', { class: 'adb-row ' + cls }, h('label', { class: 'adb-lbl' }, label), control);
export const kv = (pairs) => h('div', { class: 'adb-kv' }, pairs.map(([k, v]) => h('div', { class: 'adb-kv-row' }, h('span', { class: 'adb-k' }, k), h('span', { class: 'adb-v' }, v == null || v === '' ? '' : String(v)))));
export const section = (title, ...kids) => h('fieldset', { class: 'adb-section' }, h('legend', null, title), ...kids);
export const note = (text, kind = 'info') => h('div', { class: 'adb-note ' + kind }, icon(kind === 'warn' ? 'warning' : 'info'), h('span', null, text));
export function unsupportedPage(c, title, text) {
  clear(c).append(h('div', { class: 'adb-unsupported' }, icon('warning', 'big'), h('div', null, h('b', null, title), h('p', null, text))));
}

/** Campo de caminho com botão "..." (pasta ou arquivo). */
export function pathField(value, { folder = false, save = false, title, filters, onChange, disabled = false, start } = {}) {
  const inp = h('input', { class: 'inp', value: value || '', disabled, onchange: () => onChange?.(inp.value) });
  const btn = h('button', {
    class: 'btn adb-dots', title: 'Procurar...', disabled, onclick: async () => {
      const startPath = start?.() || inp.value || undefined;
      const p = folder ? await studio.pickFolderDialog({ title, startPath }) : await studio.pickFileDialog({ title, filters, startPath, save });
      if (p) { inp.value = p; onChange?.(p); }
    },
  }, '...');
  const el = h('div', { class: 'adb-path' }, inp, btn);
  el.input = inp;
  return el;
}

/** Escolha de logon (botão "..." do proprietário). → nome | null */
export async function loginPicker(s) {
  const rows = await studio.query(s, "SELECT name, type_desc FROM sys.server_principals WHERE type IN ('S','U','G') ORDER BY name", { db: 'master' });
  let picked = null;
  const tbl = simpleTable([{ title: 'Nome', key: 'name' }, { title: 'Tipo', key: 'type_desc' }], rows, { height: 260, onSelect: (r) => { picked = r.name; }, onDblClick: (r) => { picked = r.name; dlg.primaryButton.click(); } });
  const dlg = showDialog({ title: 'Selecionar Logon', icon: 'login', width: 460, content: h('div', { class: 'adb-pad' }, tbl),
    buttons: [{ text: 'OK', primary: true, onClick: () => (picked ? picked : false) }, { text: 'Cancelar', cancel: true }] });
  return dlg.result;
}

/** "2026-12-01 18:21:41.123" → "01/12/2026 18:21:41" */
export function fmtDate(v) {
  const m = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}:\d{2}:\d{2})/.exec(String(v ?? ''));
  return m ? `${m[3]}/${m[2]}/${m[1]} ${m[4]}` : String(v ?? '');
}
export const parseMB = (str) => { const m = /([\d.,]+)\s*(KB|MB|GB)?/i.exec(String(str ?? '')); if (!m) return 0; const n = Number(m[1].replace(',', '.')) || 0; return /KB/i.test(m[2] || '') ? n / 1024 : /GB/i.test(m[2] || '') ? n * 1024 : n; };
export const fmtMB = (n) => (Number.isFinite(n) ? n.toLocaleString('pt-BR', { minimumFractionDigits: 2, maximumFractionDigits: 2 }) + ' MB' : '');

/** Mensagem do erro com o passo que falhou (para o rodapé do diálogo). */
export function stepError(e) { return errText(e); }

/** Lista de mensagens informativas únicas, para mostrar ao usuário. */
export const uniqueLines = (msgs) => [...new Set(msgs.filter(Boolean))].join('\n');

/** Diálogo simples com texto longo e botão Fechar. */
export function textDialog(title, text, { icon: ic = 'info', width = 620 } = {}) {
  const pre = h('pre', { class: 'adb-pre' }, text);
  return showDialog({ title, icon: ic, width, height: 420, content: h('div', { class: 'adb-pad adb-fill' }, pre), buttons: [{ text: 'Fechar', primary: true }] }).result;
}

/** Tabela do RESTORE HEADERONLY num diálogo (Conteúdo da mídia). rows: objetos de HEADERONLY. */
export function headerTable(rows) {
  const T = { 1: 'Banco de Dados', 2: 'Log de Transações', 4: 'Arquivo', 5: 'Diferencial', 6: 'Diferencial de arquivo', 7: 'Parcial', 8: 'Diferencial parcial' };
  return simpleTable([
    { title: 'Posição', key: 'Position' }, { title: 'Nome', key: 'BackupName' }, { title: 'Tipo', render: (r) => T[r.BackupType] || r.BackupType },
    { title: 'Banco de Dados', key: 'DatabaseName' }, { title: 'Servidor', key: 'ServerName' }, { title: 'Início', render: (r) => fmtDate(r.BackupStartDate) },
    { title: 'Término', render: (r) => fmtDate(r.BackupFinishDate) }, { title: 'Tamanho (bytes)', key: 'BackupSize' }, { title: 'Usuário', key: 'UserName' },
  ], rows, { height: 280 });
}
