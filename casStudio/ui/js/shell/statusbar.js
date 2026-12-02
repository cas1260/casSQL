// Barra de status da casca: mensagem, servidor, logon (spid), banco, tempo, linhas e Lin/Col/Car do editor.
import { studio } from '../studio.js';
import { h, icon, clear, formatDuration } from '../ui.js';
import { S } from './state.js';
import { activeQuery } from './queries.js';
import { formatServerName } from './pure.js';

const ICON = { connected: 'connect', running: 'refresh', done: 'ok', error: 'error', cancelled: 'warning', disconnected: 'disconnect', busy: 'refresh', ok: 'ok', info: null };

export function buildStatusbar() {
  const bar = document.getElementById('statusbar');
  const msg = h('div', { class: 'sb-msg' });
  const seg = Object.fromEntries(['server', 'login', 'db', 'time', 'rows', 'pos'].map((k) => [k, h('div', { class: 'sb-seg sb-' + k })]));
  bar.append(msg, seg.server, seg.login, seg.db, seg.time, seg.rows, seg.pos);

  let override = null;      // mensagem avulsa de studio.status
  let timer = 0;

  const setMsg = (text, kind) => {
    clear(msg);
    if (!text) return;
    if (ICON[kind]) msg.append(icon(ICON[kind], kind === 'running' || kind === 'busy' ? 'spin' : ''));
    msg.append(h('span', null, text));
    bar.classList.toggle('error', kind === 'error');
  };

  function render() {
    const doc = studio.activeDocument;
    const q = activeQuery();
    const st = doc ? S.lastStatus.get(doc) : null;
    bar.style.background = q?.server?.statusColor || studio.settings.general?.statusBarColor || '';
    if (override) setMsg(override.text, override.kind);
    else if (q && st) setMsg(st.text || (q.conn ? 'Pronto' : 'Desconectado.'), st.state);
    else setMsg(doc ? 'Pronto' : studio.servers.length ? 'Pronto' : 'Pronto', 'info');

    if (q && q.conn) {
      const s = q.server || {};
      seg.server.textContent = s.name ? `${s.name}${s.product_version ? ' (' + s.product_version + ')' : ''}` : '';
      seg.login.textContent = `${s.login || s.user || ''} (${q.spid ?? ''})`;
      seg.db.textContent = q.db || '';
      const ms = st?.elapsed ?? 0;
      seg.time.textContent = formatDuration(ms);
      const n = st?.rows ?? 0;
      seg.rows.textContent = n === 1 ? '1 linha' : `${Number(n).toLocaleString('pt-BR')} linhas`;
    } else {
      for (const k of ['server', 'login', 'db', 'time', 'rows']) seg[k].textContent = '';
      if (!q && studio.servers.length) seg.server.textContent = `${studio.servers.length} servidor(es) conectado(s)`;
    }
    const c = S.lastCursor;
    seg.pos.textContent = q && c && c.doc === doc ? `Lin ${c.line}   Col ${c.col}   Car ${c.ch ?? c.col}` : '';
  }

  studio.on('status-message', (m) => {
    clearTimeout(timer);
    override = m.text ? m : null;
    render();
    if (override && (m.kind === 'info' || m.kind === 'ok')) timer = setTimeout(() => { override = null; render(); }, 8000);
  });
  studio.on('query-status', (s) => {
    if (s.doc) S.lastStatus.set(s.doc, s);
    if (s.doc === studio.activeDocument) { if (override && override.kind !== 'busy') override = null; render(); }
  });
  studio.on('query-cursor', (c) => { S.lastCursor = c; if (c.doc === studio.activeDocument) render(); });
  studio.on('document-closed', (d) => S.lastStatus.delete(d));
  for (const ev of ['document-activated', 'server-connected', 'server-disconnected', 'settings-changed']) studio.on(ev, render);
  render();
  return { render, formatServerName };
}
