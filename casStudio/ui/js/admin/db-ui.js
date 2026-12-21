// Componentes de UI compartilhados dos diálogos de banco de dados: grade editável, diálogo com páginas,
// assistente (wizard), barra de progresso e execução longa. Dono: agente ADMIN-DB.
import { api } from '../api.js';
import { SqlError } from '../sql.js';
import { h, clear, showDialog, errText } from '../ui.js';
import { withConn } from './db-common.js';

/** Grade editável. columns: [{title, width, key, kind:'text'|'number'|'select'|'check'|'ro'|'node', options(row)→[[v,t]],
 *  editable(row)→bool, render(row, redraw)→Node|string, attrs}]. rows: array de objetos (mutado pelos controles). */
export function editGrid(columns, rows, opts = {}) {
  const tbody = h('tbody');
  const wrap = h('div', { class: 'adb-grid' + (opts.class ? ' ' + opts.class : ''), style: opts.height ? `height:${opts.height}px` : null },
    h('table', { class: 'stable adb-table' },
      h('thead', null, h('tr', null, columns.map((c) => h('th', { style: c.width ? `width:${c.width}px` : null, title: c.hint || '' }, c.title)))), tbody));
  wrap.rows = rows;
  wrap.selectedIndex = -1;
  const changed = (row, col) => opts.onChange?.(row, col);
  const cell = (row, c) => {
    const ok = c.editable ? c.editable(row) !== false : true;
    const val = row[c.key];
    if (c.kind === 'node') return c.render(row, wrap.draw);
    if (c.kind === 'ro' || !ok) { const v = c.render ? c.render(row, wrap.draw) : val; return v instanceof Node ? v : h('span', { class: 'adb-ro' }, v == null ? '' : String(v)); }
    if (c.kind === 'check') return h('input', { type: 'checkbox', checked: !!val, onchange: (e) => { row[c.key] = e.target.checked; changed(row, c); } });
    if (c.kind === 'select') {
      const sel = h('select', { class: 'inp', onchange: (e) => { row[c.key] = e.target.value; changed(row, c); } });
      const fill = () => { clear(sel); for (const o of c.options(row)) { const [v, t] = Array.isArray(o) ? o : [o, o]; sel.append(h('option', { value: v, selected: String(v) === String(row[c.key] ?? '') }, t)); } };
      fill();
      sel.addEventListener('focus', () => { fill(); });
      return sel;
    }
    if (c.kind === 'number') return h('input', { class: 'inp num', type: 'number', min: c.min ?? 0, step: c.step ?? 1, value: val ?? '', ...(c.attrs || {}),
      oninput: (e) => { row[c.key] = e.target.value === '' ? null : Number(e.target.value); changed(row, c); } });
    return h('input', { class: 'inp', value: val ?? '', ...(c.attrs || {}), oninput: (e) => { row[c.key] = e.target.value; changed(row, c); } });
  };
  wrap.draw = () => {
    clear(tbody);
    wrap.rows.forEach((row, i) => {
      const tr = h('tr', { class: i === wrap.selectedIndex ? 'sel' : '', onmousedown: () => {
        if (wrap.selectedIndex === i) return;
        tbody.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel'));
        tr.classList.add('sel'); wrap.selectedIndex = i; opts.onSelect?.(row, i);
      } }, columns.map((c) => h('td', { class: c.class || '' }, cell(row, c))));
      tbody.append(tr);
    });
    if (!wrap.rows.length && opts.empty) tbody.append(h('tr', null, h('td', { colSpan: columns.length, class: 'adb-empty' }, opts.empty)));
  };
  wrap.selectedRow = () => wrap.rows[wrap.selectedIndex];
  wrap.draw();
  return wrap;
}

/** showDialog com `pages` e gancho onShow(dlg) por página (re-sincroniza páginas já renderizadas). */
export function pagedDialog(opts) {
  const dlg = showDialog(opts);
  const orig = dlg.showPage;
  dlg.showPage = (i) => { orig(i); try { opts.pages[i].onShow?.(dlg); } catch (e) { dlg.setStatus(errText(e), 'error'); } };
  return dlg;
}

export function progressBar() {
  const fill = h('div', { class: 'adb-bar-fill' });
  const text = h('span', { class: 'adb-bar-text' });
  const el = h('div', { class: 'adb-progress' }, h('div', { class: 'adb-bar' }, fill), text);
  el.set = (pct, label) => { fill.style.width = Math.max(0, Math.min(100, pct)) + '%'; text.textContent = label ?? Math.round(pct) + '%'; };
  el.set(0, '');
  return el;
}

/** Configura um botão do rodapé (texto/visível/desativado), compatível com dlg.setBusy. */
export function setBtn(btn, { text, hidden, disabled } = {}) {
  if (!btn) return;
  if (text != null) btn.textContent = text;
  if (hidden != null) btn.hidden = hidden;
  if (disabled != null) { btn.disabled = disabled; btn.dataset.disabled = disabled ? '1' : ''; }
}

/** Executa T-SQL demorado numa conexão própria e entrega o percentual ("N percent processed.") a onPercent.
 *  → mensagens informativas (strings). Lança SqlError com o texto do servidor. */
export async function runLong(s, sql, db, { onPercent, onInfo, conn } = {}) {
  const exec = async (c) => {
    const acc = await api.run(c, sql, { db: db || 'master' }, (p) => {
      for (const m of p.messages || []) {
        const k = /(\d+) percent processed/i.exec(m.text || '');
        if (k) onPercent?.(Number(k[1]));
        else if (m.kind === 'info' && m.text) onInfo?.(m.text);
      }
    });
    const err = acc.messages.find((m) => m.kind === 'error');
    if (err) throw new SqlError(err.text, acc);
    return acc.messages.filter((m) => m.kind === 'info' && m.text && !/percent processed/i.test(m.text)).map((m) => m.text);
  };
  return conn ? exec(conn) : withConn(s, db, exec);
}

/** Assistente de várias etapas.
 *  steps: [{title, render(pane, ctx, w), enter?(ctx, w), onNext?(ctx, w) → false|void, nextText?, hideBack?, hideCancel?}]
 *  w = {dlg, go(i), next(), index, setNext({text,disabled,hidden}), setBack({...}), pane}. A última etapa fecha o diálogo. */
export function wizard({ title, icon: ic = 'database', width = 800, height = 600, steps, ctx = {}, server, db, onClose }) {
  let nav, pane, backBtn, nextBtn, cancelBtn;
  const w = { ctx, index: 0 };
  const dlg = showDialog({
    title, icon: ic, width, height, server, db, onClose,
    content: (body) => {
      body.classList.add('adb-wiz');
      nav = h('ol', { class: 'adb-wiz-steps' }, steps.map((s) => h('li', null, s.title)));
      pane = h('div', { class: 'adb-wiz-pane' });
      body.append(nav, pane);
    },
    buttons: [
      { text: '< Voltar', onClick: () => { w.go(w.index - 1); return false; } },
      { text: 'Avançar >', primary: true, onClick: () => w.next() },
      { text: 'Cancelar', cancel: true },
    ],
  });
  [backBtn, nextBtn, cancelBtn] = [...dlg.el.querySelectorAll('.dlg-buttons button')];
  Object.assign(w, {
    dlg, pane, setNext: (o) => setBtn(nextBtn, o), setBack: (o) => setBtn(backBtn, o), setCancel: (o) => setBtn(cancelBtn, o),
    go(i) {
      i = Math.max(0, Math.min(steps.length - 1, i));
      w.index = i;
      const st = steps[i];
      [...nav.children].forEach((li, j) => { li.classList.toggle('active', j === i); li.classList.toggle('done', j < i); });
      clear(pane);
      dlg.setStatus('');
      setBtn(backBtn, { hidden: i === 0 || !!st.hideBack, disabled: false });
      setBtn(nextBtn, { text: st.nextText || (i === steps.length - 1 ? 'Fechar' : 'Avançar >'), disabled: false, hidden: false });
      setBtn(cancelBtn, { hidden: !!st.hideCancel });
      st.render(pane, ctx, w);
      st.enter?.(ctx, w);
    },
    async next() {
      const st = steps[w.index];
      dlg.setBusy(true);
      try {
        if ((await st.onNext?.(ctx, w)) === false) return false;
      } finally { dlg.setBusy(false); }
      if (w.index >= steps.length - 1) return true;
      w.go(w.index + 1);
      return false;
    },
  });
  w.go(0);
  return w;
}
