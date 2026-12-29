// Janela de consulta do casStudio: editor, execução incremental, resultados (grade/texto/arquivo), mensagens,
// plano, estatísticas do cliente, opções da consulta, modo SQLCMD. Dono: agente QUERY.
// Contrato: ui/js/studio.js (QueryDocument) e README. Não toca o DOM ao carregar (testes em Node usam as funções puras).
//
// Eventos emitidos (studio.emit):
//   'query-status' {doc, query, text, state, server, login, db, spid, elapsed, rows}   state: connected|running|done|error|cancelled|disconnected
//   'query-cursor' {doc, query, line, col, sel}                                          posição do cursor no editor
//   'errors' [{text, line, doc, query}]                                                  Lista de Erros (todas as mensagens de erro da última execução)
// Extensões ao QueryDocument (além do contrato): connect(), confirmClose() → Promise<bool> (transação aberta),
//   dispose(), resetClientStats(), showTab(id), onClose (atribuído também em `doc.onClose` se ainda não definido).
import { studio } from './studio.js';
import { qn, formatSqlMessage } from './sql.js';
import * as Editor from './editor.js';
const { tokenize, splitBatches } = Editor;
import { DataGrid, formatTextResults, interleave, serializeResults } from './grid.js';

const browser = typeof document !== 'undefined';
const UI = browser ? await import('./ui.js') : null;
const API = browser ? (await import('./api.js')).api : null;

// =============================================================================================
// 1. Funções puras
// =============================================================================================

/** Linha (0-based) onde o texto selecionado começa: `line_offset` da requisição. */
export function lineOffset(text, start) {
  let n = 0;
  for (let i = text.indexOf('\n'); i >= 0 && i < start; i = text.indexOf('\n', i + 1)) n++;
  return n;
}

/** Padrões de uma conexão nova (o que o servidor assume antes de qualquer SET). */
export const CONNECTION_DEFAULTS = Object.freeze({
  rowcount: 0, textsize: 2147483647, nocount: false, noexec: false, parseonly: false, arithAbort: false,
  xactAbort: false, ansiDefaults: false, ansiNulls: true, ansiPadding: true, ansiWarnings: true, quotedIdentifier: true,
  concatNullYieldsNull: true, implicitTransactions: false, isolation: 'READ COMMITTED', deadlockPriority: 'NORMAL',
  lockTimeout: -1,
});
const ANSI_GROUP = ['ansiNulls', 'ansiPadding', 'ansiWarnings', 'quotedIdentifier'];
const ON_OFF = [
  ['nocount', 'NOCOUNT'], ['noexec', 'NOEXEC'], ['parseonly', 'PARSEONLY'], ['arithAbort', 'ARITHABORT'],
  ['xactAbort', 'XACT_ABORT'], ['ansiNulls', 'ANSI_NULLS'], ['ansiPadding', 'ANSI_PADDING'], ['ansiWarnings', 'ANSI_WARNINGS'],
  ['quotedIdentifier', 'QUOTED_IDENTIFIER'], ['concatNullYieldsNull', 'CONCAT_NULL_YIELDS_NULL'],
  ['implicitTransactions', 'IMPLICIT_TRANSACTIONS'],
];
const ISOLATION = ['READ UNCOMMITTED', 'READ COMMITTED', 'REPEATABLE READ', 'SNAPSHOT', 'SERIALIZABLE'];

/** Normaliza as opções de `settings.query` (valores inválidos viram o padrão). */
export function effectiveSetOptions(q = {}) {
  const d = CONNECTION_DEFAULTS;
  const num = (v, def) => (Number.isFinite(Number(v)) && v !== '' && v != null ? Math.trunc(Number(v)) : def);
  const o = {
    rowcount: Math.max(0, num(q.rowcount, d.rowcount)),
    textsize: num(q.textsize, d.textsize) || d.textsize,
    lockTimeout: num(q.lockTimeout, d.lockTimeout),
    isolation: ISOLATION.includes(String(q.isolation || '').toUpperCase()) ? String(q.isolation).toUpperCase() : d.isolation,
    deadlockPriority: ['LOW', 'NORMAL', 'HIGH'].includes(String(q.deadlockPriority || '').toUpperCase()) ? String(q.deadlockPriority).toUpperCase() : d.deadlockPriority,
    ansiDefaults: !!q.ansiDefaults,
  };
  for (const [k] of ON_OFF) o[k] = q[k] == null ? d[k] : !!q[k];
  return o;
}

/** SETs necessários para ir do estado `applied` ao desejado `want` (ambos de effectiveSetOptions).
 *  → {sql, applied: novo estado, steps:[{sql, patch}]}. sql = '' quando nada mudou. Só envia o que difere.
 *  `patch` = chaves do estado que a instrução altera (para aplicar passo a passo se o servidor recusar algum). */
export function buildSetStatements(want, applied = { ...CONNECTION_DEFAULTS }) {
  const st = { ...applied };
  const steps = [];
  const step = (sql, patch) => { steps.push({ sql, patch }); Object.assign(st, patch); };
  if (want.ansiDefaults !== st.ansiDefaults) {
    const v = want.ansiDefaults;
    step(`SET ANSI_DEFAULTS ${v ? 'ON' : 'OFF'}`, { ansiDefaults: v, implicitTransactions: v, ...Object.fromEntries(ANSI_GROUP.map((k) => [k, v])) });
  }
  for (const [k, name] of ON_OFF) {
    if (want[k] !== st[k]) step(`SET ${name} ${want[k] ? 'ON' : 'OFF'}`, { [k]: want[k] });
  }
  if (want.rowcount !== st.rowcount) step(`SET ROWCOUNT ${want.rowcount}`, { rowcount: want.rowcount });
  if (want.textsize !== st.textsize) step(`SET TEXTSIZE ${want.textsize}`, { textsize: want.textsize });
  if (want.isolation !== st.isolation) step(`SET TRANSACTION ISOLATION LEVEL ${want.isolation}`, { isolation: want.isolation });
  if (want.deadlockPriority !== st.deadlockPriority) step(`SET DEADLOCK_PRIORITY ${want.deadlockPriority}`, { deadlockPriority: want.deadlockPriority });
  if (want.lockTimeout !== st.lockTimeout) step(`SET LOCK_TIMEOUT ${want.lockTimeout}`, { lockTimeout: want.lockTimeout });
  // NOEXEC/PARSEONLY ligados vão por último (depois deles o servidor não executaria mais nada)
  const late = (s) => /^SET (NOEXEC|PARSEONLY) ON$/.test(s.sql);
  steps.sort((a, b) => Number(late(a)) - Number(late(b)));
  return { sql: steps.map((s) => s.sql).join('\n'), applied: st, steps };
}

/** Quantas instruções INSERT/UPDATE/DELETE/MERGE e SELECT há no texto (cada lote × `GO n`). */
export function countStatements(sql) {
  let dml = 0, select = 0;
  for (const b of splitBatches(sql)) {
    const c = countBatch(b.text);
    dml += c.dml * b.repeat;
    select += c.select * b.repeat;
  }
  return { dml, select };
}

const NOT_START = {
  INSERT: new Set(['FOR', 'ON', 'OR', 'AFTER', 'OF', ',']),
  UPDATE: new Set(['FOR', 'ON', 'OR', 'AFTER', 'OF', ',', 'INSTEAD']),
  DELETE: new Set(['FOR', 'ON', 'OR', 'AFTER', 'OF', ',']),
  MERGE: new Set(['ON', 'OR']),
};
function countBatch(text) {
  let dml = 0, select = 0, depth = 0, kind = '', prev = '';
  for (const t of tokenize(text)) {
    if (t.type === 'comment') continue;
    const U = t.text.toUpperCase();
    if (t.type === 'punct' || t.type === 'operator') {
      if (t.text === '(') depth++;
      else if (t.text === ')') depth = Math.max(0, depth - 1);
      else if (t.text === ';' && depth === 0) kind = '';
      prev = t.text;
      continue;
    }
    if (t.type === 'keyword' && depth === 0) {
      if (U === 'SELECT') {
        const chained = ['UNION', 'ALL', 'INTERSECT', 'EXCEPT'].includes(prev);
        if (!chained && kind !== 'INSERT' && kind !== 'MERGE') { select++; kind = 'SELECT'; }
      } else if (NOT_START[U] && !NOT_START[U].has(prev)) {
        if (U === 'UPDATE' && /^STATISTICS$/i.test(nextWord(text, t))) { prev = U; continue; }
        dml++; kind = U;
      }
    }
    prev = t.type === 'keyword' ? U : t.text;
  }
  return { dml, select };
}
const nextWord = (text, tok) => (/^\s*([A-Za-z_]+)/.exec(text.slice(tok.start + tok.text.length)) || [])[1] || '';

/** 2026-12-01T18:21:41.1234567-03:00 (como "Horário de conclusão" do SSMS). */
export function completionTimestamp(d = new Date()) {
  const p = (n, w = 2) => String(n).padStart(w, '0');
  const off = -d.getTimezoneOffset();
  const sign = off < 0 ? '-' : '+', a = Math.abs(off);
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}.${p(d.getMilliseconds(), 3)}0000${sign}${p(Math.floor(a / 60))}:${p(a % 60)}`;
}

// ---- Estatísticas do cliente -----------------------------------------------------------------
export const STATS_ROWS = [
  { group: 'Estatísticas de Perfil de Consulta' },
  { key: 'dml', label: 'Número de instruções INSERT, DELETE e UPDATE' },
  { key: 'rows_affected', label: 'Linhas afetadas por instruções INSERT, DELETE ou UPDATE' },
  { key: 'selects', label: 'Número de instruções SELECT' },
  { key: 'rows_returned', label: 'Linhas retornadas por instruções SELECT' },
  { key: 'transactions', label: 'Número de transações' },
  { group: 'Estatísticas de Rede' },
  { key: 'roundtrips', label: 'Número de ciclos de ida e volta do servidor' },
  { key: 'packets_sent', label: 'Pacotes TDS enviados do cliente' },
  { key: 'packets_received', label: 'Pacotes TDS recebidos do servidor' },
  { key: 'bytes_sent', label: 'Bytes enviados do cliente' },
  { key: 'bytes_received', label: 'Bytes recebidos do servidor' },
  { group: 'Estatísticas de Tempo' },
  { key: 'client_ms', label: 'Tempo de processamento do cliente' },
  { key: 'elapsed_ms', label: 'Tempo total de execução' },
  { key: 'wait_ms', label: 'Tempo de espera das respostas do servidor' },
];

/** Valores de uma tentativa a partir de Stats do servidor + contagem do cliente + linhas retornadas. */
export function trialValues(stats, counts, fallback = {}) {
  const s = stats || {};
  const n = (v, d = 0) => (Number.isFinite(Number(v)) ? Number(v) : d);
  return {
    dml: counts?.dml ?? 0, selects: counts?.select ?? 0,
    rows_affected: n(s.rows_affected), rows_returned: n(s.rows_returned, fallback.rows_returned ?? 0),
    transactions: n(s.transactions), roundtrips: n(s.roundtrips, fallback.roundtrips ?? 0),
    packets_sent: n(s.packets_sent), packets_received: n(s.packets_received),
    bytes_sent: n(s.bytes_sent), bytes_received: n(s.bytes_received),
    client_ms: n(s.client_ms), elapsed_ms: n(s.elapsed_ms, fallback.elapsed_ms ?? 0), wait_ms: n(s.wait_ms),
  };
}

/** Acrescenta uma tentativa (máx. 10, a mais antiga sai). */
export function pushTrial(history, values, max = 10) {
  const h = [...history, values];
  while (h.length > max) h.shift();
  return h;
}

export const fmtNum = (v) => (v == null ? '' : String(Math.round(v * 10000) / 10000));

/** Tabela das estatísticas: colunas = mais nova primeiro ("Tentativa N" … "Tentativa 1") + "Média".
 *  → {columns:[titulo], rows:[{group}|{label, cells:[{text, arrow:'up'|'down'|'', value}], avg:{text}}]}
 *  A seta compara com a tentativa anterior (mais antiga). */
export function buildStatsTable(history) {
  const n = history.length;
  const order = history.map((_, i) => i).reverse();
  const columns = ['Estatística do Cliente', ...order.map((i) => `Tentativa ${i + 1}`), 'Média'];
  const rows = STATS_ROWS.map((def) => {
    if (def.group) return { group: def.group };
    const vals = history.map((h) => h[def.key] ?? 0);
    const cells = order.map((i) => {
      const v = vals[i], prev = i > 0 ? vals[i - 1] : null;
      return { value: v, text: fmtNum(v), arrow: prev == null || v === prev ? '' : v > prev ? 'up' : 'down' };
    });
    const avg = n ? vals.reduce((a, b) => a + b, 0) / n : 0;
    return { label: def.label, cells, avg: { value: avg, text: fmtNum(avg) } };
  });
  return { columns, rows };
}

// ---- SQLCMD ------------------------------------------------------------------------------------
function unquoteArg(s) {
  s = s.trim();
  if (s.length >= 2 && s[0] === '"' && s.endsWith('"')) return s.slice(1, -1).replace(/""/g, '"');
  return s;
}
function substitute(line, vars, errors, lineNo) {
  return line.replace(/\$\(([A-Za-z_][A-Za-z0-9_]*)\)/g, (m, name) => {
    const v = vars.get(name.toLowerCase());
    if (v == null) { errors.push({ line: lineNo, text: `Variável de script sqlcmd: "${name}" não definida.` }); return m; }
    return v;
  });
}

/** Pré-processa o modo SQLCMD no cliente. Mantém a contagem de linhas (comandos viram linhas em branco), exceto `:r`
 *  que expande o arquivo (todas as linhas do arquivo apontam para a linha do `:r`).
 *  opts: {readFile: async (path) → texto, baseDir, vars: {nome:valor}, depth}
 *  → {text, map:[linha original 1-based de cada linha de saída], onErrorExit, warnings:[{line,text}], errors:[{line,text}]} */
export async function preprocessSqlcmd(sql, opts = {}) {
  const vars = new Map(Object.entries(opts.vars || {}).map(([k, v]) => [k.toLowerCase(), String(v)]));
  const out = [], map = [], warnings = [], errors = [];
  let onErrorExit = false, stop = false;
  const depth = opts.depth || 0;
  const lines = String(sql).split('\n');
  for (let i = 0; i < lines.length && !stop; i++) {
    const raw = lines[i];
    const cr = raw.endsWith('\r') ? '\r' : '';
    const line = cr ? raw.slice(0, -1) : raw;
    const m = /^\s*:([A-Za-z]+)\b(.*)$/.exec(line);
    if (!m) {
      out.push(substitute(line, vars, errors, i + 1) + cr); map.push(i + 1);
      continue;
    }
    const cmd = m[1].toLowerCase(), arg = m[2];
    const blank = () => { out.push(cr); map.push(i + 1); };
    if (cmd === 'setvar') {
      const mm = /^\s+([A-Za-z_][A-Za-z0-9_]*)(?:\s+(.*))?$/.exec(arg);
      if (!mm) errors.push({ line: i + 1, text: 'Sintaxe incorreta do comando :setvar. Use :setvar nome valor.' });
      else {
        const val = mm[2] == null ? '' : unquoteArg(substitute(mm[2], vars, errors, i + 1));
        if (val === '') vars.delete(mm[1].toLowerCase()); else vars.set(mm[1].toLowerCase(), val);
      }
      blank();
    } else if (cmd === 'r') {
      const file = unquoteArg(substitute(arg, vars, errors, i + 1));
      blank();
      if (!file) { errors.push({ line: i + 1, text: 'Sintaxe incorreta do comando :r. Informe o nome do arquivo.' }); continue; }
      if (depth >= 10) { errors.push({ line: i + 1, text: 'Inclusões :r aninhadas demais (máximo 10).' }); continue; }
      try {
        if (!opts.readFile) throw new Error('leitura de arquivos indisponível');
        const path = /^([A-Za-z]:[\\/]|[\\/])/.test(file) || !opts.baseDir ? file : opts.baseDir.replace(/[\\/]+$/, '') + (opts.baseDir.includes('\\') ? '\\' : '/') + file;
        const text = await opts.readFile(path);
        const sub = await preprocessSqlcmd(String(text).replace(/^\ufeff/, ''), { ...opts, vars: Object.fromEntries(vars), depth: depth + 1 });
        for (const e of sub.errors) errors.push({ line: i + 1, text: `${file}: ${e.text}` });
        for (const w of sub.warnings) warnings.push({ line: i + 1, text: `${file}: ${w.text}` });
        if (sub.onErrorExit) onErrorExit = true;
        const subLines = sub.text.split('\n');
        out.pop(); map.pop();
        subLines.forEach((l) => { out.push(l.replace(/\r$/, '') + cr); map.push(i + 1); });
        // variáveis definidas no arquivo valem para o restante
        for (const [k, v] of Object.entries(sub.vars || {})) vars.set(k, v);
      } catch (e) {
        errors.push({ line: i + 1, text: `Não foi possível ler o arquivo "${file}": ${e.message || e}` });
      }
    } else if (cmd === 'on') {
      const mm = /^\s+error\s+(exit|ignore)\s*$/i.exec(arg);
      if (!mm) errors.push({ line: i + 1, text: 'Sintaxe incorreta do comando :on. Use :on error exit|ignore.' });
      else onErrorExit = mm[1].toLowerCase() === 'exit';
      blank();
    } else if (cmd === 'connect') {
      errors.push({ line: i + 1, text: 'O comando :connect não é suportado pelo cas Management Studio. Use Consulta > Conexão > Alterar Conexão.' });
      blank();
    } else if (cmd === 'exit' || cmd === 'quit') {
      blank();
      stop = true;
    } else {
      warnings.push({ line: i + 1, text: `O comando SQLCMD :${m[1]} não é suportado e foi ignorado.` });
      blank();
    }
  }
  return { text: out.join('\n'), map, onErrorExit, warnings, errors, vars: Object.fromEntries(vars) };
}

/** Linha do editor (1-based, já com line_offset) a partir da linha do texto pré-processado. */
export function mapLine(map, offset, abs) {
  if (!map || abs == null) return abs;
  const p = abs - offset;
  return offset + (map[p - 1] ?? p);
}

export const baseName = (p) => String(p || '').split(/[\\/]/).pop();
export const dirName = (p) => { const m = /^(.*)[\\/][^\\/]*$/.exec(String(p || '')); return m ? m[1] : ''; };

// =============================================================================================
// 2. Janela de consulta (DOM)
// =============================================================================================
const APP_NAME = 'cas Management Studio - Consulta';
const { h, icon, clear } = UI || {};
const MSG_DONE = 'Consulta executada com êxito.';
const reConnLost = /conex[ãa]o|connection|conn\b|n[ãa]o encontrad|not found|unknown|encerrad|closed/i;

/** Opções da consulta com todos os campos preenchidos (os SET ausentes em `q` assumem o padrão da conexão). */
export function ensureDefaults(q) {
  return { resultsMode: 'grid', maxCharsGrid: 65535, maxCharsText: 256, includeHeaders: true, copyWithHeaders: false,
    separateTab: false, discardResults: false, showMessagesTab: true, maxRows: 100000, execTimeout: 0, textDelimiter: 'column',
    customDelimiter: '|', playSoundOnDone: false, includeQueryInResults: false, gridFontSize: 12, sqlcmdMode: false,
    ...CONNECTION_DEFAULTS, ...q };
}

/** Monta a janela de consulta em `container` e devolve o QueryDocument (contrato em studio.js). */
export function mountQuery(container, doc, opts = {}) {
  const settings = opts.settings || studio.settings || {};
  let server = opts.server || null;
  let conn = null, spid = null, login = server?.login || server?.user || '', serverName = server?.name || '', serverVer = server?.product_version || '';
  let db = opts.db || server?.database || '';
  let path = opts.path || null;
  let baseTitle = baseName(path) || opts.title || String(doc?.title || 'SQLQuery1.sql').split(' - ')[0].replace(/\*$/, '');
  let inTransaction = false, dirty = false, disposed = false;
  let executing = false, cancelling = false, timer = 0, startedAt = 0, elapsedMs = 0;
  let applied = { ...CONNECTION_DEFAULTS };
  let qopts = ensureDefaults(structuredClone(settings.query || {}));
  let customized = false;
  let sqlcmd = !!qopts.sqlcmdMode;
  let resultsMode = ['grid', 'text', 'file'].includes(qopts.resultsMode) ? qopts.resultsMode : 'grid';
  let actualPlan = false, clientStats = false;
  let statsHistory = [];
  let last = null; // última execução: {results, messages, sql, offset, map, stats, timeline}
  let plans = null;
  let grids = [];
  let state = server ? 'connected' : 'disconnected', statusText = server ? '' : 'Desconectado.';
  let completed = false;

  // ---- DOM --------------------------------------------------------------------------------
  const editorHost = h('div', { class: 'qry-editor-host' });
  const editorPane = h('div', { class: 'qry-editor' }, editorHost);
  const tabsHead = h('div', { class: 'tabstrip-head' });
  const tabsBody = h('div', { class: 'tabstrip-body' });
  const tabsEl = h('div', { class: 'tabstrip qry-tabs' }, tabsHead, tabsBody);
  const resultsPane = h('div', { class: 'qry-results' }, tabsEl);
  const split = UI.splitter(editorPane, resultsPane, { ratio: 0.5, key: 'query-main' });
  const status = h('div', { class: 'qry-status' });
  const root = h('div', { class: 'qry-root' }, h('div', { class: 'qry-split' }, split), status);
  container.append(root);

  let resultsHidden = false;
  const TABS = {};
  function addTab(id, title, ic) {
    const pane = h('div', { class: 'tabstrip-pane qry-pane', hidden: true });
    const btn = h('div', { class: 'tabstrip-tab', onclick: () => showTab(id) }, ic ? icon(ic) : null, h('span', null, title));
    tabsHead.append(btn);
    tabsBody.append(pane);
    TABS[id] = { id, pane, btn, title: btn.lastChild };
    return TABS[id];
  }
  let activeTab = 'results';
  function showTab(id) {
    if (!TABS[id] || TABS[id].btn.hidden) return;
    activeTab = id;
    for (const t of Object.values(TABS)) { t.btn.classList.toggle('active', t.id === id); t.pane.hidden = t.id !== id; }
    if (id === 'results') grids.forEach((g) => g.resize());
    if (resultsHidden) toggleResultsPane(true);
  }
  function setTabVisible(id, on) {
    TABS[id].btn.hidden = !on;
    if (!on && activeTab === id) showTab('results');
  }
  addTab('results', 'Resultados', 'grid');
  addTab('messages', 'Mensagens', 'info');
  addTab('plan', 'Plano de execução', 'plan');
  addTab('stats', 'Estatísticas do Cliente', 'stats');
  setTabVisible('plan', false);
  setTabVisible('stats', false);
  const resPane = TABS.results.pane, msgPane = TABS.messages.pane;
  const msgBox = h('div', { class: 'qry-msgs', tabIndex: 0 });
  msgPane.append(msgBox);
  const stBar = {
    state: h('div', { class: 'qs-state' }),
    server: h('div', { class: 'qs-cell' }), login: h('div', { class: 'qs-cell' }), db: h('div', { class: 'qs-cell' }),
    time: h('div', { class: 'qs-cell sm' }, '00:00:00'), rows: h('div', { class: 'qs-cell sm' }, '0 linhas'),
  };
  status.append(stBar.state, stBar.server, stBar.login, stBar.db, stBar.time, stBar.rows);
  showTab('results');

  function toggleResultsPane(show) {
    resultsHidden = show == null ? !resultsHidden : !show;
    split.collapseSecond(resultsHidden);
  }

  // ---- editor -----------------------------------------------------------------------------
  let suppressChange = false;
  const editor = Editor.createEditor(editorHost, {
    value: opts.text || '', server: server || undefined, db: db || undefined,
    onChange: () => { if (!suppressChange) setDirty(true); },
    onCursor: (c) => studio.emit('query-cursor', { doc, query: qd, ...c }),
    onExecute: () => qd.execute(),
    onCommand: (name) => command(name),
  });
  try { editor.applySettings?.(settings.editor || {}); } catch { /* sem ajuste */ }
  function command(name) {
    const n = String(name || '').toLowerCase();
    if (/^(exec|executar)/.test(n)) return qd.execute();
    if (/^(parse|analis)/.test(n)) return qd.parse();
    if (/^(plan|estimated|plano)/.test(n)) return qd.estimatedPlan();
    if (/^(option|opç|opc|queryoptions)/.test(n)) return qd.queryOptions();
    return undefined;
  }

  // ---- título / status --------------------------------------------------------------------
  function titleText() {
    const where = conn ? `${serverName}.${db} (${login} (${spid}))` : 'desconectado';
    return `${baseTitle} - ${where}`;
  }
  function updateTitle() {
    doc?.setTitle?.(titleText());
    doc?.setDirty?.(dirty);
  }
  function setDirty(b) {
    if (dirty === b) return;
    dirty = b;
    doc?.setDirty?.(b);
  }
  const fmtTime = (ms) => UI.formatDuration(ms);
  function totalRows() { return (last?.results || []).reduce((a, r) => a + (r?.rows?.length || 0), 0); }
  function updateStatus(text) {
    if (text != null) statusText = text;
    const ic = { connected: 'connect', running: 'refresh', done: 'ok', error: 'error', cancelled: 'warning', disconnected: 'disconnect' }[state] || 'info';
    clear(stBar.state);
    stBar.state.append(icon(ic, state === 'running' ? 'spin' : ''), h('span', null, statusText || (conn ? 'Conectado.' : 'Desconectado.')));
    stBar.server.textContent = conn ? (serverVer ? `${serverName} (${serverVer})` : serverName) : '';
    stBar.login.textContent = conn ? `${login} (${spid})` : '';
    stBar.db.textContent = conn ? db : '';
    stBar.server.hidden = stBar.login.hidden = stBar.db.hidden = !conn;
    stBar.time.textContent = fmtTime(executing ? performance.now() - startedAt : elapsedMs);
    const n = totalRows();
    stBar.rows.textContent = n === 1 ? '1 linha' : `${n.toLocaleString('pt-BR')} linhas`;
    status.className = 'qry-status ' + state;
    status.style.background = server?.statusColor || '';
    studio.emit('query-status', {
      doc, query: qd, text: statusText, state, server: conn ? serverName : '', login, db, spid,
      elapsed: executing ? performance.now() - startedAt : elapsedMs, rows: n,
    });
  }
  function setState(s, text) { state = s; updateStatus(text); }

  // ---- renderização dos resultados --------------------------------------------------------
  let run = null; // execução corrente/última: {meta:[], grids:[], messages:[], map, offset, sql}
  let dynTabs = [];
  const plural = (n, a, b) => (n === 1 ? a : b);

  function clearResults() {
    grids.forEach((g) => g.destroy());
    grids = [];
    dynTabs.forEach((t) => { t.btn.remove(); t.pane.remove(); delete TABS[t.id]; });
    dynTabs = [];
    clear(resPane);
    clear(msgBox);
    editor.clearErrorMarkers?.();
    plans = null;
    setTabVisible('plan', false);
  }

  function ghostFor(idx, meta) {
    const ghost = h('div', { class: 'qry-ghost' });
    if (qopts.separateTab) {
      const t = addTab('res' + (idx + 1), `Resultados ${idx + 1}`, 'grid');
      dynTabs.push(t);
      t.pane.append(ghost);
      return ghost;
    }
    const box = h('div', { class: 'qry-gbox' });
    const prev = resPane.lastElementChild;
    if (prev) {
      const bar = h('div', { class: 'qry-gsplit' });
      bar.addEventListener('mousedown', (e) => dragBetween(e, prev, box));
      resPane.append(bar);
    }
    box.append(ghost);
    box.style.flexGrow = '1';
    resPane.append(box);
    box.ghost = ghost;
    return ghost;
  }

  function dragBetween(e, a, b) {
    e.preventDefault();
    const y0 = e.clientY, ha = a.offsetHeight, hb = b.offsetHeight;
    document.body.classList.add('resizing-h');
    const move = (ev) => {
      const d = Math.max(-(ha - 50), Math.min(hb - 50, ev.clientY - y0));
      a.style.flex = `0 0 ${ha + d}px`;
      b.style.flex = `0 0 ${hb - d}px`;
      grids.forEach((g) => g.resize());
    };
    const up = () => { document.body.classList.remove('resizing-h'); removeEventListener('mousemove', move); removeEventListener('mouseup', up); };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  }

  function addGrid(idx, meta) {
    resPane.classList.add('qry-grids');
    const ghost = ghostFor(idx, meta);
    const grid = new DataGrid(ghost, {
      columns: meta.columns, rows: [], fontSize: Number(qopts.gridFontSize) || 12, maxChars: qopts.maxCharsGrid,
      copyWithHeaders: qopts.copyWithHeaders, includeHeaders: qopts.includeHeaders,
      onContextMenu: () => (plans?.length ? [{ text: 'Mostrar Plano de Execução', icon: 'plan', onClick: () => showTab('plan') }] : []),
    });
    grid.setData(meta.columns, []);
    grids[idx] = grid;
    return grid;
  }

  function goToMessage(m) {
    if (m.adhoc) return; // execução avulsa (runSql): a linha não existe no editor
    const line = m.abs_line ?? m.line;
    if (!line || line < 1) return;
    editor.goToLine?.(line);
    const text = editor.getValue();
    let start = 0;
    for (let i = 1; i < line; i++) { const k = text.indexOf('\n', start); if (k < 0) return; start = k + 1; }
    let end = text.indexOf('\n', start);
    if (end < 0) end = text.length;
    // o contrato do editor não tem "selecionar intervalo": usa o método, se existir, ou a textarea nativa dele
    const sel = editor.setSelection || editor.selectRange;
    try {
      if (sel) sel.call(editor, start, end);
      else editor.el?.querySelector?.('textarea')?.setSelectionRange(start, end);
    } catch { /* sem seleção */ }
    editor.focus?.();
  }

  const msgText = (m) => (m.raw ? m.text : formatSqlMessage(m));

  function appendMessage(m) {
    const err = m.kind === 'error';
    const el = h('div', {
      class: 'qry-msg' + (err ? ' error' : '') + (m.kind === 'rows' ? ' after' : ''),
      title: err && !m.adhoc ? 'Clique duas vezes para ir à linha' : '',
      ondblclick: err && !m.adhoc ? () => goToMessage(m) : null,
    }, err ? msgText(m) : m.text);
    if (m.kind === 'rows') el.style.marginBottom = '8px';
    if (err) el.style.marginBottom = '8px';
    msgBox.append(el);
    msgBox.scrollTop = msgBox.scrollHeight;
    return el;
  }

  function addNote(text, cls = '') {
    const el = h('div', { class: 'qry-msg ' + cls }, text);
    msgBox.append(el);
    msgBox.scrollTop = msgBox.scrollHeight;
  }

  function mapMessage(m) {
    if (run?.adhoc) m = { ...m, adhoc: true };
    if (m.abs_line == null || !run?.map) return m;
    return { ...m, abs_line: mapLine(run.map, run.offset, m.abs_line) };
  }

  function showTextResult(acc) {
    resPane.classList.remove('qry-grids');
    const results = acc.results.map((r, i) => ({ ...r, afterMsg: run.meta[i]?.afterMsg }));
    let text = formatTextResults(results, run.messages, {
      headers: qopts.includeHeaders !== false, maxChars: Number(qopts.maxCharsText) || 256,
      delimiter: qopts.textDelimiter || 'column', customDelimiter: qopts.customDelimiter,
    });
    if (qopts.includeQueryInResults) text = run.sql.replace(/\s+$/, '') + '\n\n' + text;
    return text;
  }

  function renderPlanTab(list, err) {
    const pane = TABS.plan.pane;
    clear(pane);
    setTabVisible('plan', true);
    const host = h('div', { class: 'qry-plan' });
    pane.append(host);
    if (err) { host.append(h('div', { class: 'qry-msg error', style: 'padding:8px' }, UI.errText(err))); return; }
    plans = list;
    import('./planview.js').then((m) => m.renderPlan(host, list)).catch((e) => {
      host.append(h('div', { class: 'qry-empty' }, 'Plano de execução indisponível no visualizador (' + UI.errText(e) + '). Texto do plano:'),
        h('pre', { class: 'qry-text' }, (list || []).map((p) => p.text || p.statement || '').join('\n\n')));
    });
  }

  function renderStats() {
    const pane = TABS.stats.pane;
    clear(pane);
    const bar = h('div', { class: 'qry-stats-bar' },
      h('button', { class: 'btn', onclick: () => { statsHistory = []; renderStats(); } }, 'Redefinir'),
      h('span', { class: 'qry-stats-note' }, 'Últimas 10 execuções desta janela.'));
    const wrap = h('div', { class: 'qry-stats' });
    pane.append(bar, wrap);
    if (!statsHistory.length) { wrap.append(h('div', { class: 'qry-stats-note' }, 'Execute uma consulta para coletar estatísticas do cliente.')); return; }
    const t = buildStatsTable(statsHistory);
    const table = h('table', null, h('thead', null, h('tr', null, t.columns.map((c) => h('th', null, c)))));
    const body = h('tbody');
    for (const r of t.rows) {
      if (r.group) { body.append(h('tr', { class: 'grp' }, h('td', { colSpan: t.columns.length }, r.group))); continue; }
      body.append(h('tr', null, h('td', null, r.label),
        r.cells.map((c) => h('td', { class: c.arrow }, c.text, c.arrow ? (c.arrow === 'up' ? ' ↑' : ' ↓') : '')),
        h('td', { class: 'avg' }, r.avg.text)));
    }
    table.append(body);
    wrap.append(table);
  }

  // ---- conexão ----------------------------------------------------------------------------
  let connDead = false;
  async function openConnection(srv, database) {
    const r = await API.connect({ like: srv.conn, database: database || undefined, app_name: APP_NAME });
    conn = r.conn;
    spid = r.spid;
    db = r.database || database || db;
    login = r.login || srv.login || srv.user || login;
    serverName = srv.name || r.server || serverName;
    serverVer = r.product_version || srv.product_version || '';
    applied = { ...CONNECTION_DEFAULTS };
    connDead = false;
    inTransaction = false;
    server = srv;
    editor.setServer?.(srv, db);
    updateTitle();
    return r;
  }

  async function dropConnection() {
    const old = conn;
    conn = null; spid = null; inTransaction = false;
    if (old) { try { await API.disconnect(old); } catch { /* já encerrada */ } }
  }

  async function reconnect() {
    const old = conn;
    if (old) { try { await API.disconnect(old); } catch { /* já encerrada */ } }
    // as credenciais ficam no backend por `conn`; {like} funciona mesmo com a conexão morta
    const r = await API.connect({ like: old || server.conn, database: db || undefined, app_name: APP_NAME });
    conn = r.conn; spid = r.spid; applied = { ...CONNECTION_DEFAULTS }; connDead = false; inTransaction = false;
    updateTitle();
  }

  async function ensureConnected() {
    if (conn && !connDead) return true;
    if (conn && connDead) {
      try { await reconnect(); setState('connected', 'Conexão restabelecida.'); return true; } catch (e) { UI.showError(e, 'Não foi possível reconectar'); return false; }
    }
    return qd.changeConnection();
  }

  // ---- execução ---------------------------------------------------------------------------
  function startTimer() {
    startedAt = performance.now();
    clearInterval(timer);
    timer = setInterval(() => { stBar.time.textContent = fmtTime(performance.now() - startedAt); }, 1000);
  }
  function stopTimer() { clearInterval(timer); timer = 0; }

  function selectionInfo() {
    const full = editor.getValue();
    let sel = '';
    let range = null;
    try { sel = editor.getSelectionText() || ''; range = editor.getSelectionRange?.() || null; } catch { /* sem seleção */ }
    if (sel && sel.trim()) {
      // `start` (posição no texto) é inequívoco; startLine (1-based) só se faltar
      if (range && Number.isFinite(range.start)) return { text: sel, offset: lineOffset(full, range.start) };
      if (range && Number.isFinite(range.startLine)) return { text: sel, offset: Math.max(0, range.startLine - 1) };
      return { text: sel, offset: lineOffset(full, Math.max(0, full.indexOf(sel))) };
    }
    return { text: full, offset: 0 };
  }

  async function applySetOptions() {
    const want = effectiveSetOptions({ ...qopts, ansiDefaults: qopts.ansiDefaults });
    const plan = buildSetStatements(want, applied);
    if (!plan.sql) return [];
    const warns = [];
    let r = await API.exec(conn, plan.sql, {});
    if (r.has_errors) {
      // descobre qual SET o servidor recusou: reenvia um a um
      for (const s of plan.steps) {
        const one = await API.exec(conn, s.sql, {});
        if (one.has_errors) warns.push(`Não foi possível aplicar "${s.sql}": ${(one.messages.find((m) => m.kind === 'error') || {}).text || 'erro'}`);
      }
    }
    applied = plan.applied;
    return warns;
  }

  function beepDone() {
    try {
      const ac = new (window.AudioContext || window.webkitAudioContext)();
      const o = ac.createOscillator(), g = ac.createGain();
      o.connect(g); g.connect(ac.destination);
      g.gain.value = 0.08; o.frequency.value = 880;
      o.start(); o.stop(ac.currentTime + 0.15);
      setTimeout(() => ac.close(), 400);
    } catch { /* sem áudio */ }
  }

  /** override = {text, offset:0, adhoc:true}: executa um SQL avulso (runSql) sem tocar no editor. */
  async function execute(override) {
    if (executing || disposed) return;
    if (!(await ensureConnected())) return;
    const info = override || selectionInfo();
    if (!info.text.trim()) { UI.toast('Não há texto para executar.', 'warning'); return; }
    let sql = info.text, map = null;
    const offset = info.offset;
    executing = true; cancelling = false; completed = false;
    clearResults();
    resultsHidden && toggleResultsPane(true);
    last = { results: [], messages: [], sql, offset, map: null, stats: null };
    run = { meta: [], messages: [], map: null, offset, sql, errors: [], adhoc: !!override?.adhoc };
    elapsedMs = 0;
    startTimer();
    setState('running', 'Executando consulta...');
    showTab('messages');
    const preErrors = [];

    try {
      if (sqlcmd) {
        const pre = await preprocessSqlcmd(sql, {
          readFile: (p) => studio.readFile(p), baseDir: dirName(path || ''), vars: {},
        });
        pre.errors.forEach((e) => preErrors.push({ kind: 'error', raw: true, text: 'Sqlcmd: Erro: ' + e.text, number: 0, severity: 16, state: 1, line: e.line, abs_line: offset + e.line, batch: 0 }));
        pre.warnings.forEach((w) => addNote(`Linha ${offset + w.line}: ${w.text}`, 'warn'));
        sql = pre.text; map = pre.map;
        run.map = map; run.sql = sql;
        if (pre.errors.length) {
          // erros de pré-processamento impedem a execução (como o sqlcmd)
          for (const m of preErrors) { run.messages.push(m); appendMessage(m); }
          return await finish({ results: [], messages: [], stats: null, database: db, in_transaction: inTransaction }, true);
        }
        run.onErrorExit = pre.onErrorExit;
      }

      const setWarns = await applySetOptions();
      setWarns.forEach((t) => addNote(t, 'warn'));
      const t0 = performance.now();
      const req = { max_rows: Math.max(1, Number(qopts.maxRows) || 100000), timeout_s: Math.max(0, Number(qopts.execTimeout) || 0), line_offset: offset };
      let sawCancel = false;
      const acc = await API.run(conn, sql, req, (p, a) => {
        if (disposed) return;
        if (p.cancelled) sawCancel = true;
        const before = a.messages.length - (p.messages?.length || 0);
        for (const r of p.results || []) {
          if (!run.meta[r.index]) {
            run.meta[r.index] = { columns: r.columns || [], batch: r.batch, afterMsg: before, truncated: false, rows: 0 };
            if (resultsMode === 'grid' && !qopts.discardResults) addGrid(r.index, run.meta[r.index]);
          }
          const meta = run.meta[r.index];
          meta.rows += r.rows?.length || 0;
          if (r.truncated && !meta.truncated) {
            meta.truncated = true;
            addNote(`O conjunto de resultados ${r.index + 1} foi limitado a ${req.max_rows.toLocaleString('pt-BR')} linhas (Opções da Consulta > Resultados > máximo de linhas).`, 'warn');
          }
          if (resultsMode === 'grid' && !qopts.discardResults && r.rows?.length) grids[r.index]?.appendRows(r.rows);
        }
        for (const m of p.messages || []) {
          const mm = mapMessage(m);
          run.messages.push(mm);
          appendMessage(mm);
        }
        if (a.database && a.database !== db) { db = a.database; editor.setServer?.(server, db); updateTitle(); }
        inTransaction = !!a.in_transaction;
        last.results = a.results; last.messages = run.messages;
        elapsedMs = performance.now() - t0;
        stBar.time.textContent = fmtTime(performance.now() - startedAt);
        stBar.rows.textContent = totalRowsOf(a.results).toLocaleString('pt-BR') + ' linhas';
      });
      acc.cancelled = sawCancel || cancelling;
      return await finish(acc, false);
    } catch (e) {
      handleRunError(e);
    } finally {
      if (executing) { executing = false; stopTimer(); }
    }
    return undefined;
  }

  const totalRowsOf = (rs) => rs.reduce((a, r) => a + (r?.rows?.length || 0), 0);

  function handleRunError(e) {
    executing = false;
    stopTimer();
    const text = UI.errText(e);
    if (reConnLost.test(text)) connDead = true;
    const m = { kind: 'error', text: text + (connDead ? '\nA conexão será restabelecida na próxima execução.' : ''), number: 0, severity: 20, state: 0, line: 0, abs_line: 0, batch: 0 };
    run?.messages.push(m);
    appendMessage(m);
    elapsedMs = performance.now() - startedAt;
    setState('error', 'Consulta concluída com erros.');
    showTab('messages');
    studio.emit('errors', [{ text, line: 0, doc, query: qd }]);
  }

  async function finish(acc, preFailed) {
    executing = false;
    stopTimer();
    elapsedMs = performance.now() - startedAt;
    const errs = run.messages.filter((m) => m.kind === 'error');
    const cancelled = !!acc.cancelled;
    last.results = acc.results; last.stats = acc.stats; last.messages = run.messages;
    if (acc.database) db = acc.database;
    inTransaction = !!acc.in_transaction;
    if (!preFailed) {
      addNote(`Horário de conclusão: ${completionTimestamp()}`, 'done');
    }
    // resultados em texto / arquivo
    if (!preFailed && resultsMode !== 'grid' && !qopts.discardResults) {
      const text = showTextResult(acc);
      if (resultsMode === 'text') {
        clear(resPane);
        resPane.classList.remove('qry-grids');
        resPane.append(h('pre', { class: 'qry-text', tabIndex: 0 }, text));
      } else if (acc.results.some((r) => r?.columns?.length)) {
        await saveToFile(text);
      }
    }
    if (!preFailed && !qopts.discardResults && resultsMode === 'grid' && !acc.results.length) {
      resPane.append(h('div', { class: 'qry-empty' }, 'Nenhum conjunto de resultados.'));
    }
    // marcadores de erro e Lista de Erros
    if (errs.length && !run.adhoc) {
      const marks = errs.filter((m) => m.abs_line > 0).map((m) => ({ line: m.abs_line, message: m.text }));
      try { editor.setErrorMarkers?.(marks); } catch { /* sem marcadores */ }
    }
    studio.emit('errors', errs.map((m) => ({ text: msgText(m), line: run.adhoc ? 0 : m.abs_line || 0, doc, query: qd })));
    if (cancelled) setState('cancelled', 'Consulta cancelada.');
    else if (errs.length) setState('error', 'Consulta concluída com erros.');
    else setState('done', MSG_DONE);
    completed = true;
    // estatísticas e planos
    if (clientStats && !preFailed) {
      const counts = countStatements(run.sql);
      statsHistory = pushTrial(statsHistory, trialValues(acc.stats, counts, { rows_returned: totalRowsOf(acc.results), elapsed_ms: elapsedMs }));
      renderStats();
    }
    if (actualPlan && !preFailed && !cancelled) {
      try {
        const r = await API.plan(conn, run.sql, { db, actual_rows: acc.results.map((x) => x?.rows?.length || 0) });
        renderPlanTab(r.plans);
      } catch (e) { renderPlanTab(null, e); }
    }
    const nonEmpty = acc.results.some((r) => r?.columns?.length) && !qopts.discardResults;
    setTabVisible('messages', qopts.showMessagesTab !== false || errs.length > 0);
    showTab(errs.length > 0 || !nonEmpty ? 'messages' : 'results');
    if (qopts.playSoundOnDone) beepDone();
    updateStatus();
    return acc;
  }

  async function saveToFile(text) {
    const target = await studio.saveFileDialog({
      title: 'Salvar Resultados em Arquivo', defaultName: 'Resultados.rpt', filters: [['Arquivos de relatório', '.rpt'], ['Todos os arquivos', '*']],
    });
    clear(resPane);
    if (!target) { resPane.append(h('div', { class: 'qry-empty' }, 'Os resultados não foram gravados (nenhum arquivo escolhido).')); return; }
    try {
      await studio.writeFile(target, text);
      resPane.append(h('div', { class: 'qry-empty' }, `Resultados gravados em ${target}`));
      addNote(`Resultados gravados em ${target}`);
    } catch (e) {
      const m = { kind: 'error', text: 'Não foi possível gravar o arquivo: ' + UI.errText(e), number: 0, severity: 16, state: 1, line: 0, abs_line: 0, batch: 0 };
      run.messages.push(m); appendMessage(m);
    }
  }

  async function cancel() {
    if (!executing || !conn) return;
    cancelling = true;
    try { await API.cancel(conn); } catch (e) { UI.toast('Não foi possível cancelar: ' + UI.errText(e), 'error'); }
  }

  // ---- analisar / planos ------------------------------------------------------------------
  async function parse() {
    if (executing || busy) return;
    const info = selectionInfo();
    if (!info.text.trim()) return;
    clearMessagesOnly();
    showTab('messages');
    try {
      let sql = info.text, map = null;
      if (sqlcmd) {
        const pre = await preprocessSqlcmd(sql, { readFile: (p) => studio.readFile(p), baseDir: dirName(path || '') });
        pre.errors.forEach((e) => appendMessage({ kind: 'error', raw: true, text: 'Sqlcmd: Erro: ' + e.text, number: 0, severity: 16, state: 1, line: e.line, abs_line: info.offset + e.line }));
        if (pre.errors.length) { setState('error', 'Consulta concluída com erros.'); return; }
        sql = pre.text; map = pre.map;
      }
      const r = await API.parse(sql, { line_offset: info.offset });
      const errs = (r.errors || []).map((e) => ({
        kind: 'error', text: e.message, number: e.number || 102, severity: 15, state: 1, line: e.line,
        abs_line: map ? mapLine(map, info.offset, e.abs_line) : e.abs_line, batch: e.batch,
      }));
      if (!errs.length && r.valid !== false) {
        appendMessage({ kind: 'info', text: 'Comandos concluídos com êxito.' });
        editor.clearErrorMarkers?.();
        studio.emit('errors', []);
        setState('done', 'Análise concluída com êxito.');
      } else {
        errs.forEach(appendMessage);
        editor.setErrorMarkers?.(errs.filter((m) => m.abs_line > 0).map((m) => ({ line: m.abs_line, message: m.text })));
        studio.emit('errors', errs.map((m) => ({ text: msgText(m), line: m.abs_line || 0, doc, query: qd })));
        setState('error', 'Consulta concluída com erros.');
      }
      addNote(`Horário de conclusão: ${completionTimestamp()}`, 'done');
    } catch (e) {
      appendMessage({ kind: 'error', text: UI.errText(e), number: 0, severity: 16, state: 1, line: 0, abs_line: 0 });
      setState('error', 'Falha ao analisar a consulta.');
    }
  }

  function clearMessagesOnly() { clear(msgBox); editor.clearErrorMarkers?.(); }

  async function estimatedPlan() {
    if (executing || busy) return;
    if (!(await ensureConnected())) return;
    const info = selectionInfo();
    if (!info.text.trim()) return;
    setState('running', 'Gerando plano de execução estimado...');
    try {
      const r = await API.plan(conn, info.text, { db });
      renderPlanTab(r.plans);
      setState('done', 'Plano de execução estimado gerado.');
    } catch (e) {
      renderPlanTab(null, e);
      setState('error', 'Não foi possível gerar o plano de execução.');
    }
    showTab('plan');
  }

  // ---- Opções da Consulta -----------------------------------------------------------------
  function queryOptions() {
    const w = ensureDefaults({ ...qopts });
    const syncs = [];
    const bind = (ctl, get) => { syncs.push(() => get(ctl)); return ctl; };
    const chk = (label, key) => bind(UI.checkbox(label, !!w[key], { onchange: (e) => { w[key] = e.target.checked; } }), (c) => { c.checked = !!w[key]; });
    const num = (key, attrs = {}) => bind(UI.numberInput(w[key], { ...attrs, onchange: (e) => { w[key] = e.target.value === '' ? 0 : Number(e.target.value); } }), (c) => { c.value = w[key]; });
    const sel = (key, options) => bind(UI.select(options, w[key], { onchange: (e) => { w[key] = e.target.value; } }), (c) => { c.value = String(w[key]); });
    const row = (label, ctl, hint) => h('div', { class: 'row' }, h('label', { class: 'lbl' }, label), ctl, hint ? h('span', { class: 'hint' }, hint) : null);
    const pages = [
      { title: 'Execução > Geral', icon: 'execute', render: (c) => c.append(h('div', { class: 'qry-opts' },
        row('SET ROWCOUNT (0 = sem limite):', num('rowcount', { min: 0 })),
        row('SET TEXTSIZE:', num('textsize', { min: 1 })),
        row('Tempo limite de execução, em segundos (0 = ilimitado):', num('execTimeout', { min: 0 })),
        row('Máximo de linhas por conjunto de resultados:', num('maxRows', { min: 1 }), 'limite do cliente'),
        chk('Modo SQLCMD', 'sqlcmdMode'),
        h('div', { class: 'hint' }, 'O separador de lotes é GO (em linha própria).'))) },
      { title: 'Execução > Avançado', icon: 'execute', render: (c) => c.append(h('div', { class: 'qry-opts' },
        chk('SET NOCOUNT', 'nocount'), chk('SET NOEXEC', 'noexec'), chk('SET PARSEONLY', 'parseonly'),
        chk('SET CONCAT_NULL_YIELDS_NULL', 'concatNullYieldsNull'), chk('SET ARITHABORT', 'arithAbort'), chk('SET XACT_ABORT', 'xactAbort'),
        row('SET TRANSACTION ISOLATION LEVEL:', sel('isolation', ISOLATION)),
        row('SET DEADLOCK_PRIORITY:', sel('deadlockPriority', ['LOW', 'NORMAL', 'HIGH'])),
        row('SET LOCK_TIMEOUT (ms, -1 = infinito):', num('lockTimeout')))) },
      { title: 'Execução > ANSI', icon: 'execute', render: (c) => c.append(h('div', { class: 'qry-opts' },
        chk('SET ANSI_DEFAULTS', 'ansiDefaults'), chk('SET QUOTED_IDENTIFIER', 'quotedIdentifier'), chk('SET IMPLICIT_TRANSACTIONS', 'implicitTransactions'),
        chk('SET ANSI_PADDING', 'ansiPadding'), chk('SET ANSI_WARNINGS', 'ansiWarnings'), chk('SET ANSI_NULLS', 'ansiNulls'))) },
      { title: 'Resultados > Geral', icon: 'grid', render: (c) => c.append(h('div', { class: 'qry-opts' },
        row('Resultados para:', sel('resultsMode', [['grid', 'Grade'], ['text', 'Texto'], ['file', 'Arquivo']])),
        chk('Tocar um som ao concluir a consulta', 'playSoundOnDone'),
        chk('Exibir a guia Mensagens', 'showMessagesTab'))) },
      { title: 'Resultados > Grade', icon: 'grid', render: (c) => c.append(h('div', { class: 'qry-opts' },
        chk('Incluir os cabeçalhos de coluna ao copiar ou salvar os resultados', 'includeHeaders'),
        chk('Copiar com cabeçalhos', 'copyWithHeaders'),
        chk('Descartar resultados após a execução', 'discardResults'),
        chk('Exibir resultados em uma guia separada', 'separateTab'),
        row('Máximo de caracteres recuperados:', num('maxCharsGrid', { min: 1 })),
        row('Tamanho da fonte da grade (px):', num('gridFontSize', { min: 8, max: 28 })))) },
      { title: 'Resultados > Texto', icon: 'text', render: (c) => c.append(h('div', { class: 'qry-opts' },
        row('Formato de saída:', sel('textDelimiter', [['column', 'Alinhado por colunas'], ['tab', 'Delimitado por tabulação'], ['comma', 'Delimitado por vírgula'], ['space', 'Delimitado por espaço'], ['custom', 'Personalizado']])),
        row('Delimitador personalizado:', bind(UI.input(w.customDelimiter, { maxLength: 8, onchange: (e) => { w.customDelimiter = e.target.value; } }), (c2) => { c2.value = w.customDelimiter; })),
        chk('Incluir os cabeçalhos de coluna no conjunto de resultados', 'includeHeaders'),
        chk('Incluir a consulta nos resultados', 'includeQueryInResults'),
        row('Máximo de caracteres por coluna:', num('maxCharsText', { min: 1 })))) },
    ];
    return UI.showDialog({
      title: 'Opções da Consulta', width: 640, height: 440, pages,
      buttons: [
        { text: 'OK', primary: true, onClick: () => {
          qopts = ensureDefaults({ ...w });
          customized = true;
          resultsMode = ['grid', 'text', 'file'].includes(qopts.resultsMode) ? qopts.resultsMode : 'grid';
          sqlcmd = !!qopts.sqlcmdMode;
          grids.forEach((g) => g.setOptions({ fontSize: Number(qopts.gridFontSize) || 12, copyWithHeaders: qopts.copyWithHeaders, includeHeaders: qopts.includeHeaders, maxChars: qopts.maxCharsGrid }));
          setTabVisible('messages', qopts.showMessagesTab !== false);
          updateStatus();
        } },
        { text: 'Redefinir', onClick: () => { Object.assign(w, ensureDefaults(structuredClone(studio.settings?.query || {}))); syncs.forEach((f) => f()); return false; } },
        { text: 'Cancelar', cancel: true },
      ],
    }).result;
  }

  // ---- arquivo ----------------------------------------------------------------------------
  async function saveAs() {
    const target = await studio.saveFileDialog({
      title: 'Salvar Arquivo Como', defaultName: /\.[A-Za-z0-9]+$/.test(baseTitle) ? baseTitle : baseTitle + '.sql',
      filters: [['Arquivos SQL', '.sql'], ['Todos os arquivos', '*']], startPath: path ? dirName(path) : undefined,
    });
    if (!target) return false;
    const p = /\.[A-Za-z0-9]+$/.test(baseName(target)) ? target : target + '.sql';
    try { await studio.writeFile(p, editor.getValue()); } catch (e) { UI.showError(e, 'Não foi possível salvar'); return false; }
    qd.setPath(p);
    setDirty(false);
    return true;
  }
  async function save() {
    if (!path) return saveAs();
    try { await studio.writeFile(path, editor.getValue()); } catch (e) { UI.showError(e, 'Não foi possível salvar'); return false; }
    setDirty(false);
    return true;
  }

  // ---- conexão (menu) ---------------------------------------------------------------------
  async function changeConnection() {
    if (executing || busy) return false;
    const srv = await studio.connectDialog(server ? { host: server.host, port: server.port, user: server.user || server.login, database: db,
      auth_method: server.auth_method, ca_cert: server.ca_cert } : undefined);
    if (!srv) return false;
    const old = conn;
    busy = true;
    try {
      if (!(await confirmClose('alterar a conexão'))) return false;
      await openConnection(srv, srv.database || undefined);
    } catch (e) { UI.showError(e, 'Não foi possível conectar'); return false; }
    finally {
      busy = false;
      if (srv.detached && server !== srv) studio.reapDetached?.();
    }
    if (old) { try { await API.disconnect(old); } catch { /* ok */ } }
    setState('connected', 'Conectado.');
    return true;
  }

  async function disconnect() {
    if (executing) await cancel();
    if (!(await confirmClose())) return false;
    await dropConnection();
    setState('disconnected', 'Desconectado.');
    updateTitle();
    return true;
  }

  async function setDatabase(name) {
    if (!name || executing || busy) return false;
    if (!(await ensureConnected())) return false;
    try {
      const r = await API.exec(conn, 'USE ' + qn(name), {});
      const err = (r.messages || []).find((m) => m.kind === 'error');
      if (err) throw new Error(err.text);
      db = r.database || name;
      editor.setServer?.(server, db);
      updateTitle();
      updateStatus();
      return true;
    } catch (e) {
      UI.toast('Não foi possível mudar o banco de dados: ' + UI.errText(e), 'error');
      return false;
    }
  }

  async function confirmClose(action = 'fechar a janela') {
    if (executing) await cancel();
    if (!conn || !inTransaction || connDead) return true;
    const r = await UI.confirmBox(`Há transações não confirmadas. Deseja confirmá-las antes de ${action}?`, 'cas Management Studio', ['Sim', 'Não', 'Cancelar']);
    if (r == null || r === 'Cancelar') return false;
    try {
      const sql = r === 'Sim' ? 'WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION' : 'IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION';
      const res = await API.exec(conn, sql, {});
      const err = (res.messages || []).find((m) => m.kind === 'error');
      if (err) throw new Error(err.text);
      if (res.cancelled || res.has_errors || res.in_transaction) throw new Error('Não foi possível confirmar o encerramento da transação.');
      inTransaction = false;
    } catch (e) { UI.showError(e, 'Não foi possível encerrar a transação'); return false; }
    return true;
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    stopTimer();
    clearInterval(aliveTimer);
    unsubs.forEach((u) => { try { u(); } catch { /* ok */ } });
    const c = conn;
    conn = null;
    grids.forEach((g) => g.destroy());
    grids = [];
    try { editor.destroy?.(); } catch { /* ok */ }
    if (c) API.disconnect(c).catch(() => {});
  }

  // ---- QueryDocument ----------------------------------------------------------------------
  let busy = false;
  const unsubs = [];
  const qd = {
    doc, editor,
    get server() { return server; },
    get conn() { return conn; },
    get db() { return db; },
    get spid() { return spid; },
    get path() { return path; },
    get dirty() { return dirty; },
    set dirty(v) { dirty = !!v; },
    get inTransaction() { return inTransaction; },
    getText: () => editor.getValue(),
    setText: (t) => { suppressChange = true; try { editor.setValue(t); } finally { suppressChange = false; } setDirty(true); },
    getSelectionText: () => editor.getSelectionText(),
    insertText: (t) => editor.insertText(t),
    execute: async () => {
      if (executing || busy || disposed) return undefined;
      busy = true;
      try { return await execute(); } finally { busy = false; }
    },
    // executa um SQL avulso nesta janela (mesma conexão e painéis), sem ler nem alterar o editor — atalhos Alt+F1, Ctrl+1...
    runSql: async (sql) => {
      if (executing || busy || disposed || !String(sql ?? '').trim()) return undefined;
      busy = true;
      try { return await execute({ text: String(sql), offset: 0, adhoc: true }); } finally { busy = false; }
    },
    cancel, parse, estimatedPlan,
    toggleActualPlan: () => { actualPlan = !actualPlan; if (!actualPlan) setTabVisible('plan', false); return actualPlan; },
    toggleClientStats: () => {
      clientStats = !clientStats;
      setTabVisible('stats', clientStats);
      if (clientStats) { renderStats(); showTab('stats'); }
      return clientStats;
    },
    isExecuting: () => executing || busy,
    setResultsMode: (m) => { if (['grid', 'text', 'file'].includes(m)) { resultsMode = m; qopts.resultsMode = m; } return resultsMode; },
    get resultsMode() { return resultsMode; },
    get actualPlan() { return actualPlan; },
    get clientStats() { return clientStats; },
    get sqlcmdMode() { return sqlcmd; },
    toggleResultsPane: () => { toggleResultsPane(); return !resultsHidden; },
    changeConnection, disconnect, connect: () => (conn ? Promise.resolve(true) : changeConnection()),
    setDatabase,
    toggleSqlcmdMode: () => { sqlcmd = !sqlcmd; qopts.sqlcmdMode = sqlcmd; return sqlcmd; },
    queryOptions,
    save, saveAs,
    setPath: (p) => { path = p || null; baseTitle = path ? baseName(path) : baseTitle; updateTitle(); },
    confirmClose, dispose,
    showTab, resetClientStats: () => { statsHistory = []; renderStats(); },
    getResults: () => ({ results: last?.results || [], messages: last?.messages || [] }),
    saveResults: () => grids.find(Boolean)?.saveResults(),
  };

  // ---- ciclo de vida ----------------------------------------------------------------------
  // A casca fecha chamando `onClose` do registro interno (`doc.d`); o `doc` público segue o contrato de studio.js.
  for (const target of [doc, doc?.d]) {
    if (!target) continue;
    const prev = target.onClose;
    target.onClose = async () => {
      if (prev) { const r = await prev.call(target); if (r === false) return false; }
      if (!(await confirmClose())) return false;
      dispose();
      return undefined;
    };
  }
  unsubs.push(studio.on?.('settings-changed', (s) => {
    if (!customized) { qopts = ensureDefaults(structuredClone(s.query || {})); resultsMode = ['grid', 'text', 'file'].includes(qopts.resultsMode) ? qopts.resultsMode : 'grid'; sqlcmd = !!qopts.sqlcmdMode; }
    try { editor.applySettings?.(s.editor || {}); } catch { /* ok */ }
    grids.forEach((g) => g.setOptions({ fontSize: Number(qopts.gridFontSize) || 12, copyWithHeaders: qopts.copyWithHeaders, includeHeaders: qopts.includeHeaders, maxChars: qopts.maxCharsGrid }));
  }) || (() => {}));
  unsubs.push(studio.on?.('document-activated', (d) => { if (d === doc) { updateStatus(); } }) || (() => {}));
  // rede de segurança: contêiner removido sem passar por onClose → libera a conexão
  let gone = 0;
  const aliveTimer = setInterval(() => { if (container.isConnected) gone = 0; else if (++gone >= 3) dispose(); }, 2000);

  updateStatus();
  updateTitle();
  const ready = (async () => {
    if (opts.path && opts.text == null) {
      try { const t = await studio.readFile(opts.path); suppressChange = true; editor.setValue(t); suppressChange = false; setDirty(false); } catch (e) { UI.toast('Não foi possível abrir o arquivo: ' + UI.errText(e), 'error'); }
    }
    if (server) {
      setState('running', 'Conectando...');
      try { await openConnection(server, db || undefined); setState('connected', 'Conectado.'); }
      catch (e) { setState('disconnected', 'Desconectado.'); UI.showError(e, 'Não foi possível conectar'); return; }
    }
    if (opts.execute && conn) await qd.execute();
  })();
  qd.ready = ready;
  return qd;
}
