// Componentes de UI compartilhados por Monitor de Atividades, Visualizador de Log, Profiler e Relatórios. Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, clear, contextMenu, errText, toast } from '../ui.js';
import { api, TOKEN } from '../api.js';
import { csv, chartScale, fmtNum, sortRows, distinctValues, filterRows, parseConnList, addConn, removeConn, staleConns } from './server-pure.js';

// ---------------------------------------------------------------------------------------------
// Conexão própria (Monitor/Profiler): nunca deixa sessão órfã no servidor, nem ao recarregar a página.
// ---------------------------------------------------------------------------------------------
const CONNS_KEY = 'casstudio.monitorConns';
const readConns = () => { try { return parseConnList(sessionStorage.getItem(CONNS_KEY)); } catch { return []; } };
const writeConns = (list) => { try { sessionStorage.setItem(CONNS_KEY, JSON.stringify(list)); } catch { /* sessionStorage indisponível */ } };

/** Desconecta durante o descarregamento da página: fetch com keepalive leva o cabeçalho X-Studio-Token (sendBeacon não leva). */
function disconnectOnUnload(conn) {
  try {
    fetch('/api/disconnect', { method: 'POST', keepalive: true, headers: { 'Content-Type': 'application/json', 'X-Studio-Token': TOKEN }, body: JSON.stringify({ conn }) }).catch(() => {});
  } catch { /* sem fetch */ }
}

// Na carga do módulo: conexões que ficaram na lista (página recarregada com o Monitor/Profiler aberto) são desconectadas.
{
  const { reap } = staleConns(readConns(), TOKEN);
  writeConns([]);
  for (const c of reap) api.disconnect(c).catch(() => {});
}

/** Abre uma conexão só do documento (nova conexão com as credenciais de `server.conn`); cai na do Pesquisador se falhar.
 *  → {conn, own, release()}. release() é idempotente: desconecta, tira da lista e remove o ouvinte de pagehide. */
export async function ownConnection(server, appName) {
  let conn = server.conn, own = false;
  try { conn = (await api.connect({ like: server.conn, app_name: appName })).conn; own = true; } catch { /* usa a conexão do Pesquisador */ }
  if (!own) return { conn, own, release() {} };
  writeConns(addConn(readConns(), conn, TOKEN));
  let done = false;
  const onHide = () => { if (!done) { done = true; disconnectOnUnload(conn); } };
  window.addEventListener('pagehide', onHide);
  return {
    conn, own,
    release() {
      if (done) return;
      done = true;
      window.removeEventListener('pagehide', onHide);
      writeConns(removeConn(readConns(), conn, TOKEN));
      api.disconnect(conn).catch(() => {});
    },
  };
}

const cssVar = (el, name, fallback) => getComputedStyle(el).getPropertyValue(name).trim() || fallback;

/** Gráfico de linha rolante em canvas (sem bibliotecas). push(v) acrescenta um ponto; mantém `points` valores. */
export function lineChart({ title, color = '--accent', fixedMax = null, unit = '', minMax = 1, digits = 1, note = '', points = 60 }) {
  const canvas = h('canvas', { class: 'adm-chart-canvas' });
  const val = h('span', { class: 'adm-chart-val' }, '–');
  const noteEl = h('div', { class: 'adm-chart-note' }, note);
  const el = h('div', { class: 'adm-chart' }, h('div', { class: 'adm-chart-head' }, h('span', { class: 'adm-chart-title' }, title), val), canvas, noteEl);
  const data = [];
  const draw = () => {
    const w = canvas.clientWidth, ht = canvas.clientHeight;
    if (!w || !ht) return;
    const dpr = window.devicePixelRatio || 1;
    if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(ht * dpr)) { canvas.width = Math.round(w * dpr); canvas.height = Math.round(ht * dpr); }
    const g = canvas.getContext('2d');
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.clearRect(0, 0, w, ht);
    const col = cssVar(canvas, color, '#0e639c'), grid = cssVar(canvas, '--grid-line', '#ddd'), dim = cssVar(canvas, '--fg-dim', '#666');
    const { max, ticks } = chartScale(data, { fixedMax, minMax });
    const x0 = 38, x1 = w - 4, y0 = 6, y1 = ht - 6;
    g.font = '10px ' + cssVar(canvas, '--font-ui', 'sans-serif');
    g.textAlign = 'right';
    g.textBaseline = 'middle';
    for (const t of ticks) {
      const y = y1 - (t / max) * (y1 - y0);
      g.strokeStyle = grid; g.lineWidth = 1;
      g.beginPath(); g.moveTo(x0, Math.round(y) + .5); g.lineTo(x1, Math.round(y) + .5); g.stroke();
      g.fillStyle = dim;
      g.fillText(fmtNum(t, max >= 10 ? 0 : max >= 1 ? 1 : max >= 0.1 ? 2 : 3), x0 - 4, Math.min(ht - 6, Math.max(6, y)));
    }
    if (!data.length) return;
    const step = (x1 - x0) / (points - 1);
    const px = (i) => x1 - (data.length - 1 - i) * step;
    const py = (v) => y1 - (Math.min(v, max) / max) * (y1 - y0);
    g.beginPath();
    data.forEach((v, i) => (i ? g.lineTo(px(i), py(v)) : g.moveTo(px(i), py(v))));
    g.strokeStyle = col; g.lineWidth = 1.6; g.lineJoin = 'round'; g.stroke();
    g.lineTo(px(data.length - 1), y1); g.lineTo(px(0), y1); g.closePath();
    g.globalAlpha = .16; g.fillStyle = col; g.fill(); g.globalAlpha = 1;
  };
  const ro = new ResizeObserver(draw);
  ro.observe(canvas);
  return {
    el, data, draw,
    push(v) {
      data.push(Number.isFinite(v) ? v : 0);
      while (data.length > points) data.shift();
      val.textContent = fmtNum(data[data.length - 1], digits) + (unit ? ' ' + unit : '');
      draw();
    },
    setNote(t) { noteEl.textContent = t; },
    reset() { data.length = 0; val.textContent = '–'; draw(); },
    destroy() { ro.disconnect(); },
  };
}

/** Seção recolhível do Monitor de Atividades. */
export function section(title, content, { open = true, onToggle } = {}) {
  const summary = h('span', { class: 'adm-sec-sum' });
  const chev = h('span', { class: 'adm-sec-chev' });
  const body = h('div', { class: 'adm-sec-body' }, content);
  const head = h('div', { class: 'adm-sec-head', tabIndex: 0, role: 'button' }, chev, h('span', { class: 'adm-sec-title' }, title), summary);
  const el = h('div', { class: 'adm-sec' }, head, body);
  const api = {
    el, body, isOpen: () => open,
    setSummary: (t) => { summary.textContent = t ? `  ${t}` : ''; },
    set(o) { open = !!o; body.hidden = !open; clear(chev).append(icon(open ? 'chevronDown' : 'chevronRight')); onToggle?.(open); },
  };
  head.onclick = () => api.set(!open);
  head.onkeydown = (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); api.set(!open); } };
  api.set(open);
  return api;
}

/** Grade com ordenação por clique e filtro por coluna (combo com valores distintos, como o Monitor de Atividades do SSMS).
 *  columns: [{key, title, width?, align?, filter?, render?(row)→Node|string, title?(row)}]  opts: {rowKey, limit, onSelect, onDblClick,
 *  onContext(e,row), rowClass(row), sort:{key,dir}, empty} */
export function fgrid(columns, opts = {}) {
  let rows = [], sortKey = opts.sort?.key ?? null, sortDir = opts.sort?.dir ?? 'asc', selKey = null;
  const filters = {};
  const tbody = h('tbody');
  const headRow = h('tr');
  const table = h('table', { class: 'adm-grid' }, h('thead', null, headRow), tbody);
  const el = h('div', { class: 'adm-grid-wrap' }, table);
  const empty = h('div', { class: 'adm-grid-empty' }, opts.empty || 'Nenhum registro.');
  el.append(empty);
  const limit = opts.limit ?? 500;
  const rk = opts.rowKey || ((r) => JSON.stringify(r));
  let visible = [];

  const buildHead = () => {
    clear(headRow);
    for (const c of columns) {
      const t = h('span', { class: 'adm-th-t', onclick: () => { sortDir = sortKey === c.key && sortDir === 'asc' ? 'desc' : 'asc'; sortKey = c.key; buildHead(); render(); } }, c.title,
        sortKey === c.key ? h('span', { class: 'adm-th-sort' }, sortDir === 'asc' ? ' ▲' : ' ▼') : null);
      const f = c.filter ? h('button', {
        class: 'adm-th-f' + (filters[c.key] ? ' on' : ''), title: 'Filtrar',
        onclick: (e) => {
          const r = e.currentTarget.getBoundingClientRect();
          const vals = distinctValues(rows, c.key).slice(0, 200);
          contextMenu({ x: r.left, y: r.bottom }, [
            { text: '(Tudo)', checked: !filters[c.key], onClick: () => { delete filters[c.key]; buildHead(); render(); } }, '-',
            ...vals.map((v) => ({ text: v === '' ? '(vazio)' : v.length > 60 ? v.slice(0, 60) + '…' : v, checked: filters[c.key] === v, onClick: () => { filters[c.key] = v; buildHead(); render(); } })),
          ]);
        },
      }, icon('chevronDown')) : null;
      headRow.append(h('th', { style: c.width ? `width:${c.width}px;min-width:${c.width}px` : null, class: c.align === 'right' ? 'r' : '' }, t, f));
    }
  };

  const select = (tr, row) => {
    tbody.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel'));
    tr.classList.add('sel');
    selKey = rk(row);
    opts.onSelect?.(row);
  };

  function render() {
    const top = el.scrollTop;
    visible = sortRows(filterRows(rows, filters), sortKey, sortDir);
    const shown = visible.slice(0, limit);
    clear(tbody);
    for (const row of shown) {
      const tr = h('tr', {
        class: (opts.rowClass?.(row) || '') + (selKey != null && rk(row) === selKey ? ' sel' : ''),
        onclick: () => select(tr, row),
        ondblclick: () => opts.onDblClick?.(row),
        oncontextmenu: (e) => { select(tr, row); opts.onContext?.(e, row); },
      }, columns.map((c) => {
        const v = c.render ? c.render(row) : row[c.key];
        return h('td', { class: c.align === 'right' ? 'r' : '', title: c.tip ? c.tip(row) : null }, v instanceof Node ? v : v == null ? '' : String(v));
      }));
      tbody.append(tr);
    }
    empty.hidden = shown.length > 0;
    el.scrollTop = top;
    opts.onRender?.(visible.length, rows.length, visible.length > shown.length);
  }

  buildHead();
  render();
  return {
    el,
    setRows(list) { rows = list || []; render(); },
    rows: () => rows,
    visible: () => visible,
    selected: () => visible.find((r) => rk(r) === selKey) || null,
    clearFilters() { for (const k of Object.keys(filters)) delete filters[k]; buildHead(); render(); },
    filterCount: () => Object.keys(filters).length,
  };
}

/** Grava CSV (BOM + CRLF) escolhido num diálogo de arquivo. */
export async function saveCsv(defaultName, columns, rows) {
  const path = await studio.saveFileDialog({ title: 'Exportar', defaultName, filters: [['Arquivos CSV', '.csv'], ['Todos os arquivos', '*']] });
  if (!path) return false;
  await studio.writeFile(path, '\ufeff' + csv(columns, rows));
  toast(`Exportado: ${path}`, 'ok');
  return true;
}

export async function saveText(defaultName, text, filters = [['Arquivos de log', '.log'], ['Todos os arquivos', '*']]) {
  const path = await studio.saveFileDialog({ title: 'Exportar', defaultName, filters });
  if (!path) return false;
  await studio.writeFile(path, text);
  toast(`Exportado: ${path}`, 'ok');
  return true;
}

/** Executa ação assíncrona de botão: mostra erro em toast em vez de deixar a rejeição solta. */
export const guard = (fn) => async (...a) => { try { return await fn(...a); } catch (e) { toast(errText(e), 'error', 6000); } };

/** Linha "Nome do servidor" mostrada nos cabeçalhos. */
export const serverLabel = (s) => s?.name || s?.host || '';

export const nowText = () => new Date().toLocaleString('pt-BR');
