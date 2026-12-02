// XEvent Profiler por amostragem (o casSQL não tem Extended Events). Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, select, input, checkbox, errText, copyText, contextMenu } from '../ui.js';
import { statEvents, requestChanges, attributeEvents, textForHandle, fmtNum } from './server-pure.js';
import { fgrid, saveCsv, serverLabel, ownConnection } from './server-ui.js';

const INTERVALS = [[0.5, '0,5 s'], [1, '1 s'], [2, '2 s'], [5, '5 s'], [10, '10 s']];
const SQL_REQ = `SELECT r.session_id, r.request_id, DB_NAME(r.database_id) AS db, r.command, r.status, r.total_elapsed_time, r.sql_handle, CONVERT(NVARCHAR(30), r.start_time, 126) AS start_time
 FROM sys.dm_exec_requests r WHERE r.session_id <> @@SPID;`;
const SQL_STATS = 'SELECT sql_hash, sql_sample, execution_count, total_elapsed_time, total_rows, last_execution_time FROM sys.dm_exec_query_stats;';
const MAX_EVENTS = 20000;

const rowsOf = (res, i) => {
  const r = res.results?.[i];
  return r ? (r.rows || []).map((row) => Object.fromEntries(r.columns.map((c, j) => [c.name, row[j]]))) : [];
};
const fmtTime = (ms) => { const d = new Date(ms); return `${d.toLocaleTimeString('pt-BR')}.${String(d.getMilliseconds()).padStart(3, '0')}`; };
const COLS = ['Nome do Evento', 'Hora', 'Sessão', 'Banco de Dados', 'Duração (ms)', 'Linhas', 'Texto'];

/** opts: {session, db, text} pré-filtros (ex.: Rastrear Processo no Profiler). */
export async function xeventProfiler(s, opts = {}) {
  const doc = studio.openDocument({
    id: `xevent-profiler:${s.id ?? s.name}`, title: `XEvent Profiler - ${serverLabel(s)}`, icon: 'stats',
    render: (c, d) => mount(c, d, s, opts), onClose: () => doc?.teardown?.(),
  });
  if (doc.applyFilter) doc.applyFilter(opts);
  return doc;
}

function mount(container, doc, s, opts) {
  let conn = s.conn, handle = null, timer = 0, running = false, busy = false, interval = 1, seq = 0, stopped = false;
  let prevReq = null, prevStats = null;
  const events = [];
  const fSession = input(opts.session ?? '', { placeholder: 'Sessão', style: 'width:70px' });
  const fDb = input(opts.db ?? '', { placeholder: 'Banco de dados', style: 'width:130px' });
  const fText = input(opts.text ?? '', { placeholder: 'Texto contém...', style: 'width:180px' });
  const fSearch = input('', { placeholder: 'Pesquisar', style: 'width:140px' });
  const intSel = select(INTERVALS, interval, { title: 'Intervalo de amostragem', onchange: (e) => { interval = Number(e.target.value); if (running) { clearTimeout(timer); schedule(); } } });
  const status = h('span', { class: 'adm-dim' }, 'Parado');
  const detail = h('textarea', { class: 'inp adm-prof-detail', readOnly: true, spellcheck: false, placeholder: 'Selecione um evento para ver o texto completo.' });
  const detailHead = h('div', { class: 'adm-prof-detail-head' });
  const count = h('span', { class: 'adm-dim' });

  const matches = (e) => {
    if (fSession.value.trim() && String(e.session ?? '') !== fSession.value.trim()) return false;
    if (fDb.value.trim() && !String(e.db ?? '').toLowerCase().includes(fDb.value.trim().toLowerCase())) return false;
    if (fText.value.trim() && !String(e.text ?? '').toLowerCase().includes(fText.value.trim().toLowerCase())) return false;
    const q = fSearch.value.trim().toLowerCase();
    return !q || [e.name, e.session, e.db, e.text].some((v) => String(v ?? '').toLowerCase().includes(q));
  };
  const grid = fgrid([
    { key: 'name', title: COLS[0], width: 170, filter: true }, { key: 'timeText', title: COLS[1], width: 110 }, { key: 'session', title: COLS[2], width: 60, align: 'right', filter: true },
    { key: 'db', title: COLS[3], width: 110, filter: true }, { key: 'durationMs', title: COLS[4], width: 100, align: 'right', render: (e) => fmtNum(e.durationMs, 3) },
    { key: 'rows', title: COLS[5], width: 60, align: 'right' }, { key: 'text', title: COLS[6], tip: (e) => e.text, render: (e) => String(e.text ?? '').replace(/\s+/g, ' ').slice(0, 300) },
  ], {
    rowKey: (e) => e.id, limit: 1000, sort: { key: 'id', dir: 'desc' }, empty: 'Nenhum evento capturado. Clique em Iniciar e execute consultas.',
    onSelect: (e) => { detailHead.textContent = `${e.name} - ${e.timeText}${e.session != null ? ` - sessão ${e.session}` : ''}${e.db ? ` - ${e.db}` : ''}`; detail.value = e.text ?? ''; },
    onDblClick: (e) => open(e),
    onContext: (ev, e) => contextMenu(ev, [{ text: 'Abrir em Nova Consulta', icon: 'newQuery', onClick: () => open(e) }, { text: 'Copiar Texto', icon: 'copy', onClick: () => copyText(e.text ?? '') }]),
    onRender: (v, t) => { count.textContent = `${v} de ${t} eventos`; },
  });
  const refresh = () => grid.setRows(events.filter(matches));
  for (const f of [fSession, fDb, fText, fSearch]) f.addEventListener('input', refresh);
  const open = (e) => e.text ? studio.openQuery({ server: s, db: e.db || undefined, text: e.text }) : null;

  const btn = (ic, text, fn, title) => h('button', { class: 'btn', title: title || text, onclick: () => Promise.resolve(fn()).catch((e) => { status.textContent = errText(e); }) }, icon(ic), ' ', text);
  const startBtn = btn('execute', 'Iniciar', () => start()), pauseBtn = btn('stop', 'Pausar', () => pause()), stopBtn = btn('stop', 'Parar', () => stop());
  const syncBtns = () => { startBtn.disabled = running; pauseBtn.disabled = !running; stopBtn.disabled = !running && !prevReq; };

  container.append(h('div', { class: 'adm-prof' },
    h('div', { class: 'adm-note warn' }, icon('warning'), h('span', null, 'Captura por amostragem (o casSQL não tem Extended Events): consultas que terminam entre duas amostragens aparecem como sql_batch_completed com a duração média; pedidos em execução como sql_batch_starting / sql_batch_completed ao desaparecerem.')),
    h('div', { class: 'adm-mon-bar' }, startBtn, pauseBtn, stopBtn, btn('delete', 'Limpar', () => { events.length = 0; refresh(); detail.value = ''; detailHead.textContent = ''; }),
      h('label', { class: 'lbl' }, 'Intervalo:'), intSel,
      btn('save', 'Exportar', () => saveCsv('xevent-profiler.csv', COLS, grid.visible().map((e) => [e.name, new Date(e.time).toISOString(), e.session, e.db, e.durationMs, e.rows, e.text])), 'Exportar para CSV'), status),
    h('div', { class: 'adm-mon-bar' }, h('label', { class: 'lbl' }, 'Filtro:'), fSession, fDb, fText, fSearch, count),
    h('div', { class: 'adm-prof-grid' }, grid.el), detailHead, detail));
  syncBtns();

  const add = (list) => {
    for (const e of list) { e.id = ++seq; e.timeText = fmtTime(e.time); events.push(e); }
    if (events.length > MAX_EVENTS) events.splice(0, events.length - MAX_EVENTS);
  };

  async function sampleOnce() {
    const res = await studio.exec(s, `${SQL_REQ}\n${SQL_STATS}`, { conn });
    const req = rowsOf(res, 0), stats = rowsOf(res, 1), now = Date.now();
    const out = [];
    if (prevReq) {
      const { started, finished } = requestChanges(prevReq, req);
      for (const r of started) {
        const text = textForHandle(r.sql_handle, stats) ?? null;
        out.push({ name: 'sql_batch_starting', time: Date.parse(String(r.start_time).replace(' ', 'T')) || now, session: Number(r.session_id), db: r.db, durationMs: null, rows: null, text: text ?? `(${r.command}) texto indisponível`, hash: null });
      }
      const done = statEvents(prevStats, stats);
      attributeEvents(done, finished.map((r) => ({ ...r, db: r.db })));
      // pedido terminado sem entrada nova em query_stats (ex.: lote com erro): ainda assim é um evento
      for (const r of finished) {
        if (done.some((e) => e.session === Number(r.session_id))) continue;
        out.push({ name: 'sql_batch_completed', time: now, session: Number(r.session_id), db: r.db, durationMs: Number(r.total_elapsed_time) || 0, rows: null, text: textForHandle(r.sql_handle, stats) ?? `(${r.command})`, hash: null });
      }
      out.push(...done);
    } else if (prevStats == null) {
      // 1ª amostra: só referência. Nada de eventos "históricos".
    }
    prevReq = req; prevStats = stats;
    out.sort((a, b) => a.time - b.time);
    if (out.length) { add(out); refresh(); }
    status.textContent = `Capturando - ${events.length} eventos - amostra às ${new Date().toLocaleTimeString('pt-BR')}`;
  }

  function schedule() { clearTimeout(timer); if (running && !stopped) timer = setTimeout(tick, interval * 1000); }
  async function tick() {
    if (!running || busy || stopped) return;
    busy = true;
    try { await sampleOnce(); } catch (e) { status.textContent = `Falha na amostragem: ${errText(e)}`; } finally { busy = false; schedule(); }
  }
  async function ensureConn() {
    if (handle || stopped) return;
    const pending = ownConnection(s, 'cas XEvent Profiler');
    handle = await pending;
    conn = handle.conn;
    if (stopped) handle.release(); // fechado enquanto conectava
  }
  async function start() {
    if (running) return;
    await ensureConn();
    running = true; syncBtns();
    status.textContent = 'Capturando...';
    prevReq = null; prevStats = null;
    await tick();
  }
  function pause() { running = false; clearTimeout(timer); status.textContent = `Pausado - ${events.length} eventos`; syncBtns(); }
  function stop() { running = false; clearTimeout(timer); prevReq = null; prevStats = null; status.textContent = `Parado - ${events.length} eventos`; syncBtns(); }

  doc.applyFilter = (o = {}) => {
    if (o.session != null) fSession.value = String(o.session);
    if (o.db != null) fDb.value = o.db;
    if (o.text != null) fText.value = o.text;
    refresh();
  };
  doc.teardown = () => { stopped = true; running = false; clearTimeout(timer); handle?.release(); };
  if (opts.session != null) start().catch((e) => { status.textContent = errText(e); });
}
