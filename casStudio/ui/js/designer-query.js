// Construtor gráfico de consultas (4 painéis do SSMS: Diagrama, Critérios, SQL, Resultados).
// mountQueryBuilder(host, {server, db, sql, onSql(sql), results=true}) → {getSql(), setSql(s), showPanes({diagram, criteria, sql, results}), run(), destroy()}
// O modelo e a conversão SQL ↔ modelo estão em designer-qmodel.js.
import { studio } from './studio.js';
import { h, icon, toolbar, contextMenu, showDialog, tabStrip, simpleTable, checkbox, errText } from './ui.js';
import { DataGrid } from './grid.js';
import { loadColumns } from './scripting-meta.js';
import {
  parseQuery, buildSql, newQuery, newTable, newColumn, toggleOutput, hasColumn, removeTable, addRelation, joinBetween, tableOf, refText, AGGREGATES, JOIN_TYPES,
} from './designer-qmodel.js';

const JOIN_LABEL = { INNER: 'Selecionar todas as linhas de ambas as tabelas (INNER)', LEFT: 'Incluir todas as linhas da tabela da esquerda (LEFT)', RIGHT: 'Incluir todas as linhas da tabela da direita (RIGHT)', FULL: 'Incluir todas as linhas de ambas as tabelas (FULL)', CROSS: 'Produto cartesiano (CROSS)' };
const BOX_W = 190;

export async function mountQueryBuilder(host, opts) {
  const { server, db } = opts;
  let model = newQuery();
  let detached = false;
  const colCache = new Map(); // "schema.name" → [{name,type,pk}]
  const state = { panes: { diagram: true, criteria: true, sql: true, results: opts.results !== false }, sqlTimer: null, selTable: null };
  let grid = null;

  // ---- metadados ----
  async function columnsOf(t) {
    const key = `${t.schema || 'dbo'}.${t.name}`;
    if (!colCache.has(key)) {
      try {
        const cols = await loadColumns(server, db, t.schema || 'dbo', t.name);
        const pk = await studio.query(server, `SELECT c.name FROM sys.index_columns ic JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE i.is_primary_key = 1 AND i.object_id = OBJECT_ID(N'${key.replace(/'/g, "''")}')`, { db }).catch(() => []);
        const pks = new Set(pk.map((r) => r.name));
        colCache.set(key, cols.map((c) => ({ name: c.name, type: c.type, pk: pks.has(c.name) })));
      } catch { colCache.set(key, []); }
    }
    t.cols = colCache.get(key);
    return t.cols;
  }

  // ---- DOM ----
  const msg = h('div', { class: 'dsg-qd-msg', hidden: true });
  const boxesEl = h('div', { style: 'position:absolute;left:0;top:0;min-width:100%;min-height:100%' });
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('class', 'dsg-svg');
  const diagramBody = h('div', { class: 'dsg-qd-body dsg-qd-diagram' }, svg, boxesEl);
  const critBody = h('div', { class: 'dsg-qd-body' });
  const sqlBox = h('textarea', { class: 'dsg-qd-sql', spellcheck: false, value: '' });
  const resultsBody = h('div', { class: 'dsg-qd-body dsg-qd-results' });
  const pane = (key, title, body, extra) => {
    const grow = { diagram: 1.6, criteria: 1, sql: 0.6, results: 1.2 }[key];
    const el = h('div', { class: 'dsg-qd-pane', style: `flex:${grow} 1 0` }, h('div', { class: 'dsg-qd-title' }, icon(extra || 'grid'), title), body);
    return el;
  };
  const panes = {
    diagram: pane('diagram', 'Diagrama', diagramBody, 'diagram'),
    criteria: pane('criteria', 'Critérios', critBody, 'grid'),
    sql: pane('sql', 'SQL', sqlBox, 'sqlFile'),
    results: pane('results', 'Resultados', resultsBody, 'table'),
  };
  const bar = toolbar([
    { icon: 'add', text: 'Adicionar Tabela...', onClick: () => addTableDialog() },
    { icon: 'execute', text: 'Executar SQL', title: 'Executar SQL (Ctrl+R)', onClick: () => run() },
    { icon: 'parse', title: 'Verificar SQL', onClick: () => verify() },
    '-',
    { id: 'diagram', icon: 'diagram', title: 'Mostrar/ocultar Diagrama', active: true, onClick: () => togglePane('diagram') },
    { id: 'criteria', icon: 'grid', title: 'Mostrar/ocultar Critérios', active: true, onClick: () => togglePane('criteria') },
    { id: 'sql', icon: 'sqlFile', title: 'Mostrar/ocultar SQL', active: true, onClick: () => togglePane('sql') },
    { id: 'results', icon: 'table', title: 'Mostrar/ocultar Resultados', active: state.panes.results, onClick: () => togglePane('results') },
    '-',
    { icon: 'stats', text: 'Agrupar Por', title: 'Ativar/desativar GROUP BY', onClick: () => { model.groupBy = !model.groupBy; changed(); } },
  ]);
  const root = h('div', { class: 'dsg-qd' }, bar, msg, panes.diagram, panes.criteria, panes.sql, panes.results);
  host.append(root);
  if (!state.panes.results) { panes.results.hidden = true; bar.buttons.results.classList.remove('active'); }

  function togglePane(k) {
    state.panes[k] = !state.panes[k];
    panes[k].hidden = !state.panes[k];
    bar.buttons[k].classList.toggle('active', state.panes[k]);
    if (state.panes[k]) drawAll();
  }
  function showPanes(p) {
    for (const k of Object.keys(p)) { state.panes[k] = !!p[k]; panes[k].hidden = !p[k]; bar.buttons[k]?.classList.toggle('active', !!p[k]); }
    drawAll();
  }

  function setMsg(text, err = false) { msg.hidden = !text; msg.className = 'dsg-qd-msg' + (err ? ' err' : ''); msg.textContent = text || ''; }

  // ---- ciclo: modelo → SQL ----
  function changed(fromSql = false) {
    if (!fromSql) {
      detached = false;
      const s = buildSql(model);
      sqlBox.value = s;
      opts.onSql?.(s);
      setMsg('');
    }
    drawAll();
  }

  function drawAll() {
    if (state.panes.diagram) drawDiagram();
    if (state.panes.criteria) drawCriteria();
  }

  // ---- SQL → modelo ----
  sqlBox.addEventListener('input', () => {
    opts.onSql?.(sqlBox.value);
    clearTimeout(state.sqlTimer);
    state.sqlTimer = setTimeout(syncFromSql, 450);
  });
  sqlBox.addEventListener('keydown', (e) => { if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'r') { e.preventDefault(); run(); } });
  async function syncFromSql() {
    const r = parseQuery(sqlBox.value);
    if (r.error) { detached = true; setMsg(`O SQL não pode ser exibido graficamente: ${r.error} Alterações nos painéis Diagrama/Critérios substituirão o texto.`); return; }
    detached = false; setMsg('');
    const old = model;
    model = r.model;
    for (const t of model.tables) await columnsOf(t);
    // mantém posições das tabelas que já existiam
    for (const t of model.tables) { const o = old.tables.find((x) => x.schema === t.schema && x.name === t.name && x.alias === t.alias); if (o) { t.x = o.x; t.y = o.y; } }
    for (const c of model.columns) if (c.name === '*' && c.t == null && model.tables.length === 1) c.t = model.tables[0].id;
    drawAll();
  }

  async function verify() {
    try {
      const { api } = await import('./api.js');
      const r = await api.parse(sqlBox.value);
      setMsg(r.valid ? 'A sintaxe do SQL está correta.' : r.errors.map((x) => `Linha ${x.line}: ${x.message}`).join('\n'), !r.valid);
    } catch (e) { setMsg(errText(e), true); }
  }

  // ---- diagrama ----
  const colEls = new Map(); // "tid|col" → elemento
  function drawDiagram() {
    boxesEl.replaceChildren();
    colEls.clear();
    if (!model.tables.length) boxesEl.append(h('div', { class: 'dsg-dg-empty' }, 'Use "Adicionar Tabela..." para começar.'));
    for (const t of model.tables) boxesEl.append(boxFor(t));
    requestAnimationFrame(drawRelations);
  }

  function boxFor(t) {
    const cols = h('div', { class: 'dsg-box-cols' });
    const starOn = model.columns.some((c) => c.name === '*' && c.t === t.id && !c.agg && c.output);
    const all = checkbox('(Todas as Colunas)', starOn, { onchange: () => {
      if (all.checked) { model.columns = model.columns.filter((c) => !(c.t === t.id && !c.agg && c.expr == null && c.name !== '*' && !c.filter && !c.sort)); model.columns.push(newColumn(t.id, '*')); }
      else model.columns = model.columns.filter((c) => !(c.t === t.id && c.name === '*'));
      changed();
    } });
    cols.append(h('div', { class: 'dsg-box-col' }, all));
    for (const c of t.cols || []) {
      const on = !!hasColumn(model, t.id, c.name)?.output;
      const cb = h('input', { type: 'checkbox', checked: on, disabled: starOn, onchange: () => { toggleOutput(model, t.id, c.name, cb.checked); changed(); } });
      const row = h('div', { class: 'dsg-box-col', 'data-t': t.id, 'data-c': c.name, title: `${c.name} (${c.type})` }, cb, c.pk ? icon('key') : null, h('span', null, c.name), h('span', { class: 't' }, c.type));
      row.addEventListener('mousedown', (e) => { if (e.target === cb) return; startLink(e, t, c); });
      colEls.set(`${t.id}|${c.name}`, row);
      cols.append(row);
    }
    const title = h('div', { class: 'dsg-box-title' }, icon(t.args != null ? 'function' : 'table'), h('span', null, t.alias ? `${t.name} (${t.alias})` : `${t.schema ? t.schema + '.' : ''}${t.name}`),
      h('span', { class: 'x', title: 'Remover do diagrama', onmousedown: (e) => e.stopPropagation(), onclick: () => { removeTable(model, t.id); changed(); } }, '×'));
    const box = h('div', { class: 'dsg-box' + (state.selTable === t.id ? ' sel' : ''), style: { left: t.x + 'px', top: t.y + 'px', width: BOX_W + 'px' }, 'data-id': t.id }, title, cols);
    title.addEventListener('mousedown', (e) => {
      if (e.button !== 0) return;
      e.preventDefault(); state.selTable = t.id;
      const sx = e.clientX, sy = e.clientY, ox = t.x, oy = t.y;
      const mv = (ev) => { t.x = Math.max(0, ox + ev.clientX - sx); t.y = Math.max(0, oy + ev.clientY - sy); box.style.left = t.x + 'px'; box.style.top = t.y + 'px'; drawRelations(); };
      const up = () => { removeEventListener('mousemove', mv); removeEventListener('mouseup', up); };
      addEventListener('mousemove', mv); addEventListener('mouseup', up);
    });
    box.addEventListener('contextmenu', (e) => contextMenu(e, [
      { text: 'Remover', icon: 'delete', onClick: () => { removeTable(model, t.id); changed(); } },
      { text: 'Selecionar Todas as Colunas', onClick: () => { for (const c of t.cols || []) toggleOutput(model, t.id, c.name, true); changed(); } },
      { text: 'Propriedades de Alias...', onClick: () => aliasDialog(t) },
    ]));
    return box;
  }

  async function aliasDialog(t) {
    const inp = h('input', { class: 'inp', value: t.alias || '', style: 'width:100%' });
    const ok = await showDialog({ title: 'Alias da tabela', width: 360, resizable: false, content: h('div', { class: 'form' }, h('label', { class: 'lbl' }, `Alias para ${t.name}`), inp), buttons: [{ text: 'OK', primary: true, onClick: () => inp.value }, { text: 'Cancelar', cancel: true }] }).result;
    if (ok == null) return;
    t.alias = ok.trim() || null; changed();
  }

  // relações (linhas)
  const NS = 'http://www.w3.org/2000/svg';
  function anchor(el, side) {
    const b = boxesEl.getBoundingClientRect(), r = el.getBoundingClientRect();
    return { x: (side === 'r' ? r.right : r.left) - b.left + diagramBody.scrollLeft * 0, y: r.top + r.height / 2 - b.top };
  }
  function drawRelations() {
    svg.replaceChildren();
    const rect = boxesEl.getBoundingClientRect();
    svg.setAttribute('width', Math.max(rect.width, diagramBody.scrollWidth)); svg.setAttribute('height', Math.max(rect.height, diagramBody.scrollHeight));
    for (const j of model.joins) {
      for (const c of j.conds) {
        const a = colEls.get(`${c.l.t}|${c.l.col}`), b = colEls.get(`${c.r.t}|${c.r.col}`);
        const ta = tableOf(model, c.l.t), tb = tableOf(model, c.r.t);
        if (!ta || !tb) continue;
        const ay = a ? anchor(a, 'r').y : ta.y + 12, by = b ? anchor(b, 'l').y : tb.y + 12;
        const aRight = ta.x + BOX_W <= tb.x;
        const x1 = aRight ? ta.x + BOX_W : ta.x, x2 = aRight ? tb.x : tb.x + BOX_W;
        const mid = aRight ? (x1 + x2) / 2 : Math.max(x1, x2) + 20;
        const d = aRight ? `M${x1},${ay} H${mid} V${by} H${x2}` : `M${x1},${ay} H${x1 > x2 ? x1 + 20 : x1 - 20} V${by} H${x2}`;
        const p = document.createElementNS(NS, 'path'); p.setAttribute('d', d); p.setAttribute('class', 'rel');
        p.addEventListener('contextmenu', (e) => relationMenu(e, j, c));
        p.addEventListener('dblclick', (e) => relationMenu(e, j, c));
        svg.append(p);
        const lab = document.createElementNS(NS, 'text'); lab.setAttribute('x', mid + 3); lab.setAttribute('y', Math.min(ay, by) + 12);
        lab.textContent = j.type === 'INNER' ? '' : j.type[0]; svg.append(lab);
      }
    }
  }

  function relationMenu(e, j, c) {
    e.preventDefault();
    contextMenu({ x: e.clientX, y: e.clientY }, [
      ...JOIN_TYPES.filter((x) => x !== 'CROSS').map((tp) => ({ text: JOIN_LABEL[tp], checked: j.type === tp, onClick: () => { j.type = tp; changed(); } })),
      '-',
      { text: 'Remover Junção', icon: 'delete', onClick: () => { j.conds = j.conds.filter((x) => x !== c); if (!j.conds.length) model.joins = model.joins.filter((x) => x !== j); changed(); } },
    ]);
  }

  // criar relação arrastando coluna → coluna
  function startLink(e, t, c) {
    if (e.button !== 0) return;
    e.preventDefault();
    const line = document.createElementNS(NS, 'path'); line.setAttribute('class', 'drag'); svg.append(line);
    const from = e.currentTarget, a = anchor(from, 'r');
    const mv = (ev) => {
      const b = boxesEl.getBoundingClientRect();
      line.setAttribute('d', `M${a.x},${a.y} L${ev.clientX - b.left},${ev.clientY - b.top}`);
      const over = document.elementFromPoint(ev.clientX, ev.clientY)?.closest?.('.dsg-box-col');
      boxesEl.querySelectorAll('.dsg-box-col.drop').forEach((x) => x.classList.remove('drop'));
      if (over && over !== from && over.dataset.t) over.classList.add('drop');
    };
    const up = (ev) => {
      removeEventListener('mousemove', mv); removeEventListener('mouseup', up);
      const over = document.elementFromPoint(ev.clientX, ev.clientY)?.closest?.('.dsg-box-col');
      line.remove();
      boxesEl.querySelectorAll('.dsg-box-col.drop').forEach((x) => x.classList.remove('drop'));
      if (over && over !== from && over.dataset.t && over.dataset.t !== t.id) { addRelation(model, { t: t.id, col: c.name }, { t: over.dataset.t, col: over.dataset.c }); changed(); }
    };
    addEventListener('mousemove', mv); addEventListener('mouseup', up);
  }

  // ---- critérios ----
  function drawCriteria() {
    const g = model.groupBy || model.columns.some((c) => c.agg);
    const head = ['Coluna', 'Alias', 'Tabela', 'Saída', 'Tipo de Classificação', 'Ordem de Classificação', ...(g ? ['Agrupar Por'] : []), 'Filtro', 'Ou...'];
    const table = h('table', { class: 'dsg-qd-crit' }, h('thead', null, h('tr', null, head.map((x, i) => h('th', { style: i === 3 ? 'width:50px' : null }, x)))));
    const body = h('tbody');
    const text = (v, on, ph = '') => h('input', { type: 'text', value: v ?? '', placeholder: ph, onchange: (e) => on(e.target.value) });
    const rows = [...model.columns];
    rows.push(null);
    for (const c of rows) {
      if (!c) { body.append(h('tr', null, h('td', { colSpan: head.length, class: 'hint', style: 'padding:3px 6px' }, 'Marque colunas no diagrama ou digite uma expressão abaixo.'),)); continue; }
      const t = c.t ? tableOf(model, c.t) : null;
      const colCell = c.expr != null ? text(c.expr, (v) => { c.expr = v; changed(); }) : h('span', { style: 'padding:0 4px' }, c.name === '*' ? '*' : c.name);
      const sortSel = h('select', { onchange: (e) => { c.sort = e.target.value; if (c.sort && !c.sortOrder) c.sortOrder = Math.max(0, ...model.columns.map((x) => x.sortOrder || 0)) + 1; if (!c.sort) c.sortOrder = 0; changed(); } },
        [['', ''], ['ASC', 'Crescente'], ['DESC', 'Decrescente']].map(([v, tx]) => h('option', { value: v, selected: c.sort === v }, tx)));
      const aggSel = h('select', { onchange: (e) => { c.agg = e.target.value; changed(); } }, AGGREGATES.map(([v, tx]) => h('option', { value: v, selected: c.agg === v }, tx)));
      const tr = h('tr', null,
        h('td', null, colCell), h('td', null, text(c.alias, (v) => { c.alias = v.trim(); changed(); })),
        h('td', null, h('span', { style: 'padding:0 4px;color:var(--fg-dim)' }, t ? t.alias || t.name : '')),
        h('td', { class: 'chk' }, h('input', { type: 'checkbox', checked: c.output, onchange: (e) => { c.output = e.target.checked; changed(); } })),
        h('td', null, sortSel),
        h('td', null, text(c.sortOrder || '', (v) => { c.sortOrder = Number(v) || 0; changed(); })),
        ...(g ? [h('td', null, aggSel)] : []),
        h('td', null, text(c.filter, (v) => { c.filter = v.trim(); changed(); }, '')),
        h('td', null, text((c.or || []).join(' | '), (v) => { c.or = v.split('|').map((x) => x.trim()).filter(Boolean); changed(); })));
      tr.addEventListener('contextmenu', (e) => contextMenu(e, [{ text: 'Excluir', icon: 'delete', onClick: () => { model.columns = model.columns.filter((x) => x !== c); changed(); } }]));
      body.append(tr);
    }
    // linha para nova expressão
    const add = h('input', { type: 'text', placeholder: 'Nova expressão ou coluna (ex.: COUNT(*), Preco * Qtd)', onchange: (e) => { const v = e.target.value.trim(); if (v) { model.columns.push(newColumn(null, '', { expr: v })); changed(); } } });
    body.lastChild.replaceChildren(h('td', { colSpan: head.length }, add));
    table.append(body);
    critBody.replaceChildren(table);
  }

  // ---- adicionar tabela ----
  async function addTableDialog() {
    const kinds = [
      ['Tabelas', `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.tables ORDER BY 1, 2`],
      ['Exibições', `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.views ORDER BY 1, 2`],
      ['Funções', `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.objects WHERE type = 'IF' ORDER BY 1, 2`],
      ['Sinônimos', `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.synonyms ORDER BY 1, 2`],
    ];
    const lists = [];
    const strip = tabStrip(kinds.map(([title, sql], i) => ({ title, render: async (pane) => {
      const t = simpleTable([{ title: 'Nome', render: (r) => `${r.s}.${r.name}` }], [], { height: 260, onDblClick: (r) => add(r, i) });
      lists[i] = t; pane.append(t);
      try { t.setRows(await studio.query(server, sql, { db })); } catch (e) { pane.append(h('div', { class: 'hint' }, errText(e))); }
    } })));
    const add = async (row, kind) => {
      const t = newTable(row.s, row.name, { args: kind === 2 ? '' : null });
      if (kind === 2) { t.args = ''; }
      t.x = 20 + (model.tables.length % 4) * (BOX_W + 30); t.y = 20 + Math.floor(model.tables.length / 4) * 260;
      await columnsOf(t);
      model.tables.push(t);
      await autoJoins(t);
      changed();
    };
    const dlg = showDialog({
      title: 'Adicionar Tabela', icon: 'table', width: 460, height: 420, content: h('div', { style: 'flex:1;display:flex;flex-direction:column;min-height:0' }, strip),
      buttons: [{ text: 'Adicionar', primary: true, onClick: async () => { const i = strip.selected ?? 0; const r = lists[i]?.selected(); if (!r) return false; await add(r, i); return false; } }, { text: 'Fechar', cancel: true }],
    });
    await dlg.result;
  }

  /** Junções automáticas a partir das FKs entre a tabela nova e as já presentes. */
  async function autoJoins(t) {
    if (model.tables.length < 2 || t.args != null) return;
    const names = model.tables.filter((x) => x !== t && x.args == null).map((x) => `N'${`${x.schema || 'dbo'}.${x.name}`.replace(/'/g, "''")}'`);
    if (!names.length) return;
    try {
      const me = `N'${`${t.schema || 'dbo'}.${t.name}`.replace(/'/g, "''")}'`;
      const rows = await studio.query(server, `SELECT SCHEMA_NAME(po.schema_id) AS ps, po.name AS pn, pc.name AS pcol, SCHEMA_NAME(ro.schema_id) AS rs, ro.name AS rn, rc.name AS rcol FROM sys.foreign_key_columns fkc JOIN sys.objects po ON po.object_id = fkc.parent_object_id JOIN sys.objects ro ON ro.object_id = fkc.referenced_object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id WHERE (fkc.parent_object_id = OBJECT_ID(${me}) AND fkc.referenced_object_id IN (${names.map((n) => `OBJECT_ID(${n})`).join(',')})) OR (fkc.referenced_object_id = OBJECT_ID(${me}) AND fkc.parent_object_id IN (${names.map((n) => `OBJECT_ID(${n})`).join(',')}))`, { db });
      const find = (s, n) => model.tables.find((x) => (x.schema || 'dbo') === s && x.name === n);
      for (const r of rows) {
        const a = find(r.ps, r.pn), b = find(r.rs, r.rn);
        if (a && b && a !== b) addRelation(model, { t: a.id, col: r.pcol }, { t: b.id, col: r.rcol });
      }
    } catch { /* sem junção automática */ }
  }

  // ---- executar ----
  async function run() {
    const sql = sqlBox.value.trim();
    if (!sql) { setMsg('Não há SQL para executar.', true); return; }
    if (!state.panes.results) togglePane('results');
    resultsBody.replaceChildren(h('div', { class: 'hint', style: 'padding:6px' }, 'Executando...'));
    try {
      const r = await studio.exec(server, sql, { db, maxRows: 5000 });
      const res = r.results?.[0];
      resultsBody.replaceChildren();
      if (!res) { resultsBody.append(h('div', { class: 'hint', style: 'padding:6px' }, (r.messages || []).map((m) => m.text).join('\n') || 'Comando concluído.')); return; }
      const holder = h('div', { style: 'position:absolute;inset:0' });
      resultsBody.append(holder);
      grid?.destroy?.();
      grid = new DataGrid(holder);
      grid.setData(res.columns, res.rows);
      if (res.truncated) setMsg('Mostrando as primeiras 5000 linhas.');
    } catch (e) { resultsBody.replaceChildren(h('div', { class: 'dsg-qd-msg err' }, errText(e))); }
  }

  // ---- API ----
  async function setSql(sql) {
    sqlBox.value = sql || '';
    if (!String(sql || '').trim()) { model = newQuery(); changed(true); return; }
    const r = parseQuery(sql);
    if (r.error) { detached = true; setMsg(`O SQL não pode ser exibido graficamente: ${r.error} Alterações nos painéis Diagrama/Critérios substituirão o texto.`); model = newQuery(); drawAll(); return; }
    model = r.model;
    for (const t of model.tables) await columnsOf(t);
    for (const c of model.columns) if (c.name === '*' && c.t == null && model.tables.length === 1) c.t = model.tables[0].id;
    model.tables.forEach((t, i) => { t.x = 20 + (i % 4) * (BOX_W + 30); t.y = 20 + Math.floor(i / 4) * 260; });
    drawAll();
  }

  await setSql(opts.sql);
  return {
    el: root, getSql: () => sqlBox.value, setSql, showPanes, run, verify, addTable: addTableDialog, isDetached: () => detached,
    destroy: () => { grid?.destroy?.(); clearTimeout(state.sqlTimer); },
  };
}

export { joinBetween, refText, checkbox };
