// Barras de ferramentas Padrão e Editor SQL (com combo de bancos de dados).
import { studio } from '../studio.js';
import { h, icon, clear, toolbar, errText } from '../ui.js';
import { commands, run, isEnabled, isChecked, textOf } from './registry.js';
import { S } from './state.js';
import { activeQuery } from './queries.js';
import { qn } from '../sql.js';

function cmdButton(id, over = {}) {
  const c = commands.get(id);
  const b = h('button', { class: 'tb-btn' + (over.text ? ' with-text' : ''), title: over.title || c?.title || (c ? textOf(c) : id), dataset: { cmd: id }, onclick: () => run(id) },
    icon(over.icon || c?.icon || 'file'), over.text ? h('span', null, over.text) : null);
  return b;
}

const SEP = () => h('div', { class: 'tb-sep' });

export function buildToolbars() {
  const host = document.getElementById('toolbars');
  const standard = h('div', { class: 'toolbar tb-standard' }, h('div', { class: 'tb-grip' }),
    cmdButton('file.newQuery', { icon: 'newQuery', text: 'Nova Consulta', title: 'Nova Consulta (Ctrl+N)' }),
    SEP(), cmdButton('file.open'), cmdButton('file.save'), cmdButton('file.saveAll'),
    SEP(), cmdButton('edit.undo'), cmdButton('edit.redo'),
    SEP(), cmdButton('view.explorer', { icon: 'explorer' }), cmdButton('view.registered'), cmdButton('view.templates'), cmdButton('view.properties'),
    SEP(), cmdButton('tools.activity'));

  const dbCombo = h('select', { class: 'tb-combo', title: 'Banco de dados disponível (Ctrl+U)', disabled: true, onchange: () => changeDb(dbCombo.value) });
  const sqlBar = h('div', { class: 'toolbar tb-sql' }, h('div', { class: 'tb-grip' }),
    dbCombo, SEP(),
    cmdButton('query.execute', { text: 'Executar' }), cmdButton('query.cancel'), cmdButton('query.parse'),
    SEP(), cmdButton('query.estimatedPlan'), cmdButton('query.actualPlan'), cmdButton('query.clientStats'),
    SEP(), cmdButton('query.design'), cmdButton('query.options'), cmdButton('edit.intellisenseToggle'),
    SEP(), cmdButton('query.resText'), cmdButton('query.resGrid'), cmdButton('query.resFile'),
    SEP(), cmdButton('edit.comment'), cmdButton('edit.uncomment'), cmdButton('edit.outdent'), cmdButton('edit.indent'),
    SEP(), cmdButton('query.templateParams'));
  host.append(standard, sqlBar);

  let dbKey = '', loading = 0;
  async function loadDbs(q) {
    const my = ++loading;
    const dbs = await studio.query(q.server, 'SELECT name FROM sys.databases ORDER BY name', { conn: q.conn }).catch(() => []);
    if (my !== loading || activeQuery() !== q) return;
    const cur = q.db;
    const names = dbs.map((d) => d.name);
    if (cur && !names.includes(cur)) names.unshift(cur);
    clear(dbCombo);
    for (const n of names) dbCombo.append(h('option', { value: n, selected: n === cur }, n));
    dbCombo.value = cur || names[0] || '';
    dbCombo.disabled = false;
  }

  async function changeDb(name) {
    const q = activeQuery();
    if (!q || !name || name === q.db) return;
    const ok = await q.setDatabase(name);
    if (ok === false) dbCombo.value = q.db;
  }

  /** Reflete o estado atual: habilita/marca botões, atualiza o combo de bancos. */
  function refresh() {
    const t = studio.settings.general.toolbars || {};
    standard.hidden = t.standard === false;
    sqlBar.hidden = t.sqlEditor === false;
    host.hidden = standard.hidden && sqlBar.hidden;
    for (const b of host.querySelectorAll('[data-cmd]')) {
      const c = commands.get(b.dataset.cmd);
      if (!c) continue;
      b.disabled = !isEnabled(c);
      b.classList.toggle('active', isChecked(c));
    }
    const q = activeQuery();
    if (!q?.conn) {
      if (dbKey !== '') { dbKey = ''; clear(dbCombo); dbCombo.disabled = true; }
      return;
    }
    const key = `${q.conn}`;
    if (key !== dbKey) { dbKey = key; loadDbs(q); }
    else if (dbCombo.value !== q.db && [...dbCombo.options].some((o) => o.value === q.db)) dbCombo.value = q.db;
    else if (q.db && ![...dbCombo.options].some((o) => o.value === q.db)) { dbKey = ''; refresh(); }
    dbCombo.disabled = q.isExecuting();
  }

  const api = { refresh, focusDb() { if (!dbCombo.disabled) { dbCombo.focus(); dbCombo.showPicker?.(); } }, dbCombo };
  S.toolbars = api;
  // Os módulos emitem os eventos antes de atualizar o próprio estado (ex.: isExecuting): lê o estado no quadro seguinte.
  let pending = 0;
  const later = () => { if (!pending) pending = setTimeout(() => { pending = 0; refresh(); }, 30); };
  for (const ev of ['document-activated', 'document-closed', 'query-status', 'settings-changed', 'server-connected', 'server-disconnected']) studio.on(ev, later);
  refresh();
  return api;
}

export { errText, qn };
