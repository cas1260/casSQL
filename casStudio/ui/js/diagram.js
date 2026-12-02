// Diagramas de Banco de Dados (SSMS). Contrato (README): openDiagram(server, db, name|null).
// Extras exportados (o Pesquisador de Objetos usa): listDiagrams(server, db) → [{name, modified}] · deleteDiagram(server, db, name).
// Persistência: o casSQL não tem sysdiagrams útil; os diagramas ficam em dbo.cas_diagrams(name, definition, modified),
// criada sob confirmação. Modelo/geometria/SQL em diagram-model.js.
import { studio } from './studio.js';
import { h, icon, toolbar, contextMenu, showDialog, confirmBox, alertBox, promptBox, showError, toast, simpleTable, copyText, errText, field, input, select } from './ui.js';
import { q2 } from './sql.js';
import * as D from './diagram-model.js';
import { tableDesigner } from './designer.js';

const supportExists = async (server, db) => (await studio.query(server, D.supportExistsSql(), { db }))[0]?.e === '1';

/** Diagramas salvos do banco (vazio se a tabela de suporte não existir). */
export async function listDiagrams(server, db) {
  try {
    if (!(await supportExists(server, db))) return [];
    return (await studio.query(server, D.listSql(), { db })).map((r) => ({ name: r.name, modified: r.modified }));
  } catch { return []; }
}

export async function deleteDiagram(server, db, name) {
  if (!(await supportExists(server, db))) return;
  await studio.exec(server, D.deleteSql(name), { db });
  studio.emit('objects-changed', { server, db });
}

async function ensureSupport(server, db) {
  if (await supportExists(server, db)) return true;
  const a = await confirmBox('O banco de dados não tem os objetos de suporte necessários para usar diagramas. Deseja criá-los?', 'cas Management Studio', ['Sim', 'Não']);
  if (a !== 'Sim') return false;
  await studio.exec(server, D.createSupportSql(), { db });
  return true;
}

// ---------------------------------------------------------------------------------------------
async function loadSchemaInfo(server, db, keys) {
  const info = new Map();
  if (!keys.length) return info;
  const objs = keys.map((k) => `N'${k.replace(/'/g, "''")}'`);
  const ids = objs.map((o) => `OBJECT_ID(${o})`).join(',');
  const [cols, pks, fks] = await studio.queryAll(server, `
SELECT SCHEMA_NAME(o.schema_id) AS s, o.name AS t, c.name, ty.name AS type_name, c.max_length, c.precision, c.scale, c.is_nullable, c.column_id FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id JOIN sys.types ty ON ty.user_type_id = c.user_type_id WHERE c.object_id IN (${ids}) ORDER BY o.object_id, c.column_id;
SELECT SCHEMA_NAME(o.schema_id) AS s, o.name AS t, c.name FROM sys.indexes i JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id JOIN sys.objects o ON o.object_id = i.object_id WHERE i.is_primary_key = 1 AND i.object_id IN (${ids});
SELECT fk.name AS fk, fk.delete_referential_action AS od, fk.update_referential_action AS ou, SCHEMA_NAME(po.schema_id) AS ps, po.name AS pn, pc.name AS pcol, SCHEMA_NAME(ro.schema_id) AS rs, ro.name AS rn, rc.name AS rcol, fkc.constraint_column_id AS ord FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id JOIN sys.objects po ON po.object_id = fk.parent_object_id JOIN sys.objects ro ON ro.object_id = fk.referenced_object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id WHERE fk.parent_object_id IN (${ids}) AND fk.referenced_object_id IN (${ids}) ORDER BY fk.name, fkc.constraint_column_id`, { db });
  const { typeDisplay } = await import('./sql.js');
  for (const c of cols) {
    const k = `${c.s}.${c.t}`;
    if (!info.has(k)) info.set(k, { cols: [], fks: [] });
    info.get(k).cols.push({ name: c.name, type: typeDisplay(c.type_name, c.max_length, c.precision, c.scale), nullable: c.is_nullable === '1', pk: false, fk: false });
  }
  for (const p of pks) { const c = info.get(`${p.s}.${p.t}`)?.cols.find((x) => x.name === p.name); if (c) c.pk = true; }
  const byFk = new Map();
  for (const r of fks) {
    if (!byFk.has(r.fk)) byFk.set(r.fk, { name: r.fk, child: `${r.ps}.${r.pn}`, parent: `${r.rs}.${r.rn}`, onDelete: Number(r.od), onUpdate: Number(r.ou), columns: [] });
    byFk.get(r.fk).columns.push({ child: r.pcol, parent: r.rcol });
    const c = info.get(`${r.ps}.${r.pn}`)?.cols.find((x) => x.name === r.pcol); if (c) c.fk = true;
  }
  for (const fk of byFk.values()) info.get(fk.child)?.fks.push(fk);
  return info;
}

// ---------------------------------------------------------------------------------------------
export async function openDiagram(server, db, name = null) {
  let dg = D.newDiagram();
  let diagramName = name;
  let info = new Map(); // key → {cols, fks}
  let dirty = false, doc = null, sel = null, relSel = null;
  const NS = 'http://www.w3.org/2000/svg';

  if (name) {
    try {
      const r = await studio.query(server, D.loadSql(name), { db });
      if (!r.length) throw new Error(`O diagrama "${name}" não foi encontrado.`);
      dg = D.deserialize(String(r[0].definition ?? ''));
    } catch (e) { return showError(e, 'Diagramas de Banco de Dados'); }
  }

  const titleText = () => `${diagramName || 'Diagrama1'} - ${server.name || server.host || ''}.${db}${dirty ? '*' : ''}`;
  const setDirty = (b) => { dirty = b; doc?.setDirty?.(b); doc?.setTitle?.(titleText()); };

  // ---- DOM ----
  const canvas = h('div', { class: 'dsg-dg-canvas' });
  const svg = document.createElementNS(NS, 'svg'); svg.setAttribute('class', 'dsg-svg');
  const boxes = h('div', { style: 'position:absolute;left:0;top:0' });
  canvas.append(svg, boxes);
  const empty = h('div', { class: 'dsg-dg-empty' }, 'Use "Adicionar Tabela" para incluir tabelas no diagrama.');
  const view = h('div', { class: 'dsg-dg-view', tabIndex: 0 }, canvas, empty);
  const viewSel = select(D.VIEWS, dg.view, { class: 'inp', style: 'width:150px', title: 'Exibição das tabelas', onchange: () => { dg.view = viewSel.value; for (const t of dg.tables) t.view = null; setDirty(true); draw(); } });
  viewSel.className = 'inp';
  const zoomSel = select(D.ZOOMS.map((z) => [z, Math.round(z * 100) + '%']), dg.zoom, { onchange: () => setZoom(Number(zoomSel.value)) });
  zoomSel.className = 'inp';
  const tb = toolbar([
    { icon: 'save', title: 'Salvar Diagrama (Ctrl+S)', onClick: () => save() },
    '-',
    { icon: 'add', text: 'Adicionar Tabela...', onClick: () => addTableDialog() },
    { icon: 'table', text: 'Nova Tabela...', title: 'Criar uma tabela nova no banco', onClick: () => newTable() },
    { icon: 'delete', title: 'Remover Tabela do Diagrama', onClick: () => removeSelected(false) },
    { icon: 'delete', text: 'Excluir Tabela do Banco...', onClick: () => removeSelected(true) },
    '-',
    { icon: 'diagram', text: 'Organizar', title: 'Organizar Tabelas automaticamente', onClick: () => arrange(true) },
    { icon: 'add', text: 'Adicionar Relacionadas', title: 'Adicionar as tabelas relacionadas por chave estrangeira', onClick: () => addRelated() },
    '-',
    h('span', { class: 'hint', style: 'padding:0 4px' }, 'Exibir:'), viewSel,
    h('span', { class: 'hint', style: 'padding:0 4px' }, 'Zoom:'), zoomSel,
    '-',
    { icon: 'copy', text: 'Copiar como Imagem', title: 'Copia o diagrama como imagem PNG (ou SVG, se o navegador não permitir)', onClick: () => copyImage() },
    { icon: 'refresh', title: 'Atualizar do banco', onClick: () => refreshInfo(true) },
  ], 'dsg-dg-tb');
  const root = h('div', { class: 'dsg-doc dsg-dg' }, tb, view);

  // ---- dados ----
  const keyOfT = D.keyOf;
  const infoOf = (t) => info.get(keyOfT(t)) || { cols: [], fks: [] };
  const viewOf = (t) => t.view || dg.view;

  async function refreshInfo(redraw) {
    const alive = [];
    const missing = [];
    const next = await loadSchemaInfo(server, db, dg.tables.map(keyOfT));
    for (const t of dg.tables) (next.has(keyOfT(t)) ? alive : missing).push(t);
    info = next;
    if (missing.length) { dg.tables = alive; toast(`${missing.length} tabela(s) não existem mais no banco e saíram do diagrama.`, 'warning', 6000); setDirty(true); }
    if (redraw) draw();
  }

  function edges() {
    const out = [];
    for (const t of dg.tables) for (const fk of infoOf(t).fks) if (dg.tables.some((x) => keyOfT(x) === fk.parent)) out.push({ from: fk.child, to: fk.parent, fk });
    return out;
  }

  // ---- desenho ----
  function draw() {
    boxes.replaceChildren();
    empty.hidden = dg.tables.length > 0;
    canvas.style.transform = `scale(${dg.zoom})`;
    zoomSel.value = String(dg.zoom);
    viewSel.value = dg.view;
    const els = new Map();
    for (const t of dg.tables) { const el = boxFor(t); boxes.append(el); els.set(keyOfT(t), el); }
    drawRelations();
    const w = Math.max(0, ...dg.tables.map((t) => t.x + D.BOX_W + 80)), hh = Math.max(0, ...dg.tables.map((t) => t.y + D.boxHeight(infoOf(t).cols, viewOf(t)) + 80));
    canvas.style.width = w + 'px'; canvas.style.height = hh + 'px';
    view.style.setProperty('--dg-w', w * dg.zoom + 'px');
  }

  function boxFor(t) {
    const v = viewOf(t), cols = infoOf(t).cols;
    const rows = h('div', { class: 'dsg-box-cols', style: 'max-height:none;overflow:visible' });
    for (const c of D.visibleColumns(cols, v)) {
      const row = h('div', { class: 'dsg-box-col', 'data-t': keyOfT(t), 'data-c': c.name, style: `height:${D.ROW_H}px` }, c.pk ? icon('key') : c.fk ? icon('fkey') : h('span', { class: 'ic' }), h('span', null, D.columnLabel(c, v)));
      row.addEventListener('mousedown', (e) => startLink(e, t, c, row));
      rows.append(row);
    }
    const title = h('div', { class: 'dsg-box-title' }, icon('table'), h('span', null, `${t.schema}.${t.name}`),
      h('span', { class: 'x', title: 'Remover do diagrama', onmousedown: (e) => e.stopPropagation(), onclick: () => { sel = t; removeSelected(false); } }, '×'));
    const box = h('div', { class: 'dsg-box' + (sel === t ? ' sel' : ''), style: { left: t.x + 'px', top: t.y + 'px', width: D.BOX_W + 'px' } }, title, rows);
    title.addEventListener('mousedown', (e) => {
      if (e.button !== 0 || e.target.classList.contains('x')) return;
      e.preventDefault(); select_(t); view.focus();
      const sx = e.clientX, sy = e.clientY, ox = t.x, oy = t.y; let moved = false;
      const mv = (ev) => { moved = true; t.x = Math.max(0, Math.round((ox + (ev.clientX - sx) / dg.zoom) / 5) * 5); t.y = Math.max(0, Math.round((oy + (ev.clientY - sy) / dg.zoom) / 5) * 5); box.style.left = t.x + 'px'; box.style.top = t.y + 'px'; drawRelations(); };
      const up = () => { removeEventListener('mousemove', mv); removeEventListener('mouseup', up); if (moved) { setDirty(true); draw(); } };
      addEventListener('mousemove', mv); addEventListener('mouseup', up);
    });
    box.addEventListener('mousedown', () => select_(t));
    box.addEventListener('contextmenu', (e) => { select_(t); tableMenu(e, t); });
    return box;
  }

  function select_(t) {
    if (sel === t) return;
    sel = t; relSel = null;
    [...boxes.children].forEach((el, i) => el.classList.toggle('sel', dg.tables[i] === t));
  }

  function tableMenu(e, t) {
    const views = D.VIEWS.map(([k, label]) => ({ text: label, checked: viewOf(t) === k, onClick: () => { t.view = k === dg.view ? null : k; setDirty(true); draw(); } }));
    contextMenu(e, [
      { text: 'Remover Tabela do Diagrama', icon: 'delete', onClick: () => removeSelected(false) },
      { text: 'Excluir Tabela do Banco de Dados...', icon: 'delete', onClick: () => removeSelected(true) },
      '-',
      { text: 'Modo de Exibição de Tabela', submenu: views },
      { text: 'Adicionar Tabelas Relacionadas', onClick: () => addRelated(t) },
      '-',
      { text: 'Abrir no Designer de Tabela', icon: 'table', onClick: () => tableDesigner(server, db, { schema: t.schema, name: t.name }) },
      { text: 'Selecionar as 1000 Linhas Superiores', onClick: () => studio.invoke('./editdata.js', 'selectTopRows', server, db, { schema: t.schema, name: t.name }, 1000) },
      { text: 'Gerar Script da Tabela (CREATE)', icon: 'script', onClick: () => studio.invoke('./scripting.js', 'scriptAs', server, db, { schema: t.schema, name: t.name, type: 'TABLE' }, 'CREATE', 'window') },
    ]);
  }

  // ---- relações ----
  const anchorY = (t, name) => D.colY(t, infoOf(t).cols, viewOf(t), name);
  function drawRelations() {
    svg.replaceChildren();
    const find = (k) => dg.tables.find((t) => keyOfT(t) === k);
    const w = Math.max(1, ...dg.tables.map((t) => t.x + D.BOX_W + 90)), hh = Math.max(1, ...dg.tables.map((t) => t.y + D.boxHeight(infoOf(t).cols, viewOf(t)) + 90));
    svg.setAttribute('width', w); svg.setAttribute('height', hh);
    for (const { from, to, fk } of edges()) {
      const child = find(from), parent = find(to);
      if (!child || !parent) continue;
      const ya = anchorY(child, fk.columns[0].child), yb = anchorY(parent, fk.columns[0].parent);
      const rel = D.relationPath(child, parent, ya, yb);
      const p = document.createElementNS(NS, 'path'); p.setAttribute('d', rel.d); p.setAttribute('class', 'rel' + (relSel === fk ? ' sel' : ''));
      const tip = document.createElementNS(NS, 'title'); tip.textContent = `${fk.name}: ${from} → ${to}`; p.append(tip);
      p.addEventListener('mousedown', (e) => { e.stopPropagation(); relSel = fk; sel = null; drawRelations(); view.focus(); });
      p.addEventListener('contextmenu', (e) => { relSel = fk; relationMenu(e, fk); });
      svg.append(p);
      const m = D.endMarks(rel);
      for (const dd of [m.fk, m.key]) { const q = document.createElementNS(NS, 'path'); q.setAttribute('d', dd); q.setAttribute('class', 'mark'); svg.append(q); }
    }
  }

  function relationMenu(e, fk) {
    contextMenu(e, [
      { text: `Relação ${fk.name}`, disabled: true },
      '-',
      { text: 'Excluir Relação do Banco de Dados...', icon: 'delete', onClick: async () => {
        const a = await confirmBox(`Excluir a restrição de chave estrangeira ${fk.name} do banco de dados?`, 'cas Management Studio', ['Sim', 'Não']);
        if (a !== 'Sim') return;
        const [s, n] = [fk.child.slice(0, fk.child.indexOf('.')), fk.child.slice(fk.child.indexOf('.') + 1)];
        try { await studio.exec(server, `ALTER TABLE ${q2(s, n)} DROP CONSTRAINT ${'[' + fk.name.replace(/]/g, ']]') + ']'}`, { db }); await refreshInfo(true); toast('Relação excluída.', 'ok'); } catch (err) { showError(err); }
      } },
    ]);
  }

  // criar relação arrastando coluna → coluna
  function startLink(e, t, c, rowEl) {
    if (e.button !== 0) return;
    e.preventDefault(); e.stopPropagation(); select_(t); view.focus();
    const line = document.createElementNS(NS, 'path'); line.setAttribute('class', 'drag'); svg.append(line);
    const a = { x: t.x + D.BOX_W, y: anchorY(t, c.name) };
    const toCanvas = (ev) => { const r = canvas.getBoundingClientRect(); return { x: (ev.clientX - r.left) / dg.zoom, y: (ev.clientY - r.top) / dg.zoom }; };
    const mv = (ev) => {
      const p = toCanvas(ev); line.setAttribute('d', `M${a.x},${a.y} L${p.x},${p.y}`);
      boxes.querySelectorAll('.dsg-box-col.drop').forEach((x) => x.classList.remove('drop'));
      const over = document.elementFromPoint(ev.clientX, ev.clientY)?.closest?.('.dsg-box-col');
      if (over && over !== rowEl) over.classList.add('drop');
    };
    const up = (ev) => {
      removeEventListener('mousemove', mv); removeEventListener('mouseup', up);
      boxes.querySelectorAll('.dsg-box-col.drop').forEach((x) => x.classList.remove('drop'));
      line.remove();
      const over = document.elementFromPoint(ev.clientX, ev.clientY)?.closest?.('.dsg-box-col');
      if (over && over !== rowEl && over.dataset.t) createRelation({ key: keyOfT(t), col: c.name }, { key: over.dataset.t, col: over.dataset.c });
    };
    addEventListener('mousemove', mv); addEventListener('mouseup', up);
  }

  /** Diálogo "Relação de Chave Estrangeira": origem arrastada = coluna da tabela filha, destino = pai. */
  async function createRelation(from, to) {
    const split = (k) => ({ schema: k.slice(0, k.indexOf('.')), name: k.slice(k.indexOf('.') + 1) });
    const pk = (k) => infoOf(split(k) && { schema: split(k).schema, name: split(k).name }).cols;
    // o lado que contém uma chave primária é o pai; sem PK dos dois lados, o destino é o pai
    const fromCol = pk(from.key).find((c) => c.name === from.col), toCol = pk(to.key).find((c) => c.name === to.col);
    let child = from, parent = to;
    if (fromCol?.pk && !toCol?.pk) { child = to; parent = from; }
    const rel = { name: '', child: split(child.key), parent: split(parent.key), columns: [{ child: child.col, parent: parent.col }], onDelete: 0, onUpdate: 0 };
    rel.name = D.defaultFkName(rel.child.name, rel.parent.name, [...info.values()].flatMap((i) => i.fks.map((f) => f.name)));
    const name = input(rel.name);
    const upd = select([[0, 'Nenhuma Ação'], [1, 'Cascata'], [2, 'Definir Nulo'], [3, 'Definir Padrão']], 0, { onchange: () => { rel.onUpdate = Number(upd.value); } });
    const del = select([[0, 'Nenhuma Ação'], [1, 'Cascata'], [2, 'Definir Nulo'], [3, 'Definir Padrão']], 0, { onchange: () => { rel.onDelete = Number(del.value); } });
    const ok = await showDialog({
      title: 'Relações de Chave Estrangeira', icon: 'fkey', width: 520, resizable: false,
      content: h('div', { class: 'form' }, field('Nome da relação', name),
        field('Tabela de chave primária', h('span', null, `${rel.parent.schema}.${rel.parent.name} (${rel.columns[0].parent})`)),
        field('Tabela de chave estrangeira', h('span', null, `${rel.child.schema}.${rel.child.name} (${rel.columns[0].child})`)),
        field('Regra de UPDATE', upd), field('Regra de DELETE', del),
        h('div', { class: 'hint' }, 'A relação será criada no banco de dados com ALTER TABLE ... ADD CONSTRAINT ao confirmar.')),
      script: async () => D.addForeignKeySql({ ...rel, name: name.value }) + '\nGO\n', server, db,
      buttons: [{ text: 'OK', primary: true, onClick: async (dlg) => {
        rel.name = name.value.trim();
        if (!rel.name) throw new Error('Informe o nome da relação.');
        dlg.setBusy(true);
        try { await studio.exec(server, D.addForeignKeySql(rel), { db }); } finally { dlg.setBusy(false); }
        return true;
      } }, { text: 'Cancelar', cancel: true }],
    }).result;
    if (!ok) return;
    studio.emit('objects-changed', { server, db, folder: 'tables' });
    await refreshInfo(true);
    toast(`Relação ${rel.name} criada.`, 'ok');
  }

  // ---- ações ----
  async function addTables(rows) {
    const have = new Set(dg.tables.map(keyOfT));
    const add = rows.filter((r) => !have.has(`${r.s}.${r.name}`));
    if (!add.length) return;
    let x = 30, y = 30;
    if (dg.tables.length) { x = Math.max(...dg.tables.map((t) => t.x)) + D.BOX_W + 60; y = 30; }
    for (const r of add) { dg.tables.push({ schema: r.s, name: r.name, x, y, view: null }); y += 40; x += 20; }
    await refreshInfo(false);
    if (dg.tables.length === add.length + have.size && !have.size) arrange(false);
    setDirty(true); draw();
  }

  async function addTableDialog() {
    let rows = [];
    try { rows = await studio.query(server, `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.tables ORDER BY 1, 2`, { db }); } catch (e) { return showError(e); }
    const have = new Set(dg.tables.map(keyOfT));
    const t = simpleTable([{ title: 'Tabela', render: (r) => `${r.s}.${r.name}` }], rows.filter((r) => !have.has(`${r.s}.${r.name}`)), { height: 260, onDblClick: (r) => { addTables([r]); dlg.setStatus(`${r.s}.${r.name} adicionada.`, 'ok'); } });
    const dlg = showDialog({
      title: 'Adicionar Tabela', icon: 'table', width: 440, height: 400, content: h('div', { style: 'flex:1;display:flex;flex-direction:column;min-height:0;padding:4px' }, t),
      buttons: [{ text: 'Adicionar', primary: true, onClick: async () => { const r = t.selected(); if (!r) return false; await addTables([r]); dlg.setStatus(`${r.s}.${r.name} adicionada.`, 'ok'); return false; } }, { text: 'Fechar', cancel: true }],
    });
    await dlg.result;
  }

  async function addRelated(only = null) {
    const targets = only ? [only] : sel ? [sel] : dg.tables;
    if (!targets.length) return;
    const keys = targets.map(keyOfT).map((k) => `N'${k.replace(/'/g, "''")}'`);
    const ids = keys.map((k) => `OBJECT_ID(${k})`).join(',');
    try {
      const rows = await studio.query(server, `SELECT DISTINCT SCHEMA_NAME(o.schema_id) AS s, o.name FROM sys.foreign_keys fk JOIN sys.objects o ON o.object_id = CASE WHEN fk.parent_object_id IN (${ids}) THEN fk.referenced_object_id ELSE fk.parent_object_id END WHERE fk.parent_object_id IN (${ids}) OR fk.referenced_object_id IN (${ids})`, { db });
      const before = dg.tables.length;
      await addTables(rows);
      if (dg.tables.length === before) toast('Não há tabelas relacionadas a adicionar.', 'info');
    } catch (e) { showError(e); }
  }

  async function newTable() {
    studio.invoke('./designer.js', 'tableDesigner', server, db, null);
    toast('Depois de salvar a tabela, use "Adicionar Tabela" para incluí-la no diagrama.', 'info', 6000);
  }

  async function removeSelected(fromDb) {
    if (!sel) { toast('Selecione uma tabela no diagrama.', 'warning'); return; }
    const t = sel;
    if (fromDb) {
      const a = await confirmBox(`Excluir a tabela ${t.schema}.${t.name} do BANCO DE DADOS? Os dados serão perdidos e a operação não pode ser desfeita.`, 'cas Management Studio', ['Sim', 'Não']);
      if (a !== 'Sim') return;
      try { await studio.exec(server, `DROP TABLE ${q2(t.schema, t.name)}`, { db }); } catch (e) { return showError(e); }
      studio.emit('objects-changed', { server, db, folder: 'tables' });
    }
    dg.tables = dg.tables.filter((x) => x !== t); sel = null;
    setDirty(true); await refreshInfo(false); draw();
  }

  function arrange(markDirty) {
    const heights = Object.fromEntries(dg.tables.map((t) => [keyOfT(t), D.boxHeight(infoOf(t).cols, viewOf(t))]));
    const pos = D.autoLayout(dg.tables.map(keyOfT), edges().map((e) => ({ from: e.from, to: e.to })), heights);
    for (const t of dg.tables) { const p = pos.get(keyOfT(t)); if (p) { t.x = p.x; t.y = p.y; } }
    if (markDirty) { setDirty(true); draw(); }
  }

  function setZoom(z) { dg.zoom = z; setDirty(true); draw(); }

  // ---- salvar / imagem ----
  async function save() {
    try {
      if (!(await ensureSupport(server, db))) return false;
      let n = diagramName;
      if (!n) {
        const existing = (await listDiagrams(server, db)).map((d) => d.name);
        let i = 1; while (existing.includes(`Diagram_${i}`)) i++;
        n = await promptBox('Escolher nome do diagrama:', `Diagram_${i}`, 'Salvar Diagrama');
        if (n == null) return false;
        n = n.trim();
        if (!n) return false;
        if (existing.includes(n)) {
          const a = await confirmBox(`Já existe um diagrama chamado "${n}". Substituí-lo?`, 'cas Management Studio', ['Sim', 'Não']);
          if (a !== 'Sim') return false;
        }
      }
      await studio.exec(server, D.saveSql(n, D.serialize(dg)), { db });
      diagramName = n;
      setDirty(false);
      studio.emit('objects-changed', { server, db });
      toast(`Diagrama "${n}" salvo.`, 'ok');
      return true;
    } catch (e) { await showError(e, 'Salvar Diagrama'); return false; }
  }

  function toSvgText() {
    const w = Math.max(1, ...dg.tables.map((t) => t.x + D.BOX_W + 40)), hh = Math.max(1, ...dg.tables.map((t) => t.y + D.boxHeight(infoOf(t).cols, viewOf(t)) + 40));
    const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
    const cs = getComputedStyle(document.documentElement);
    const col = (v, fb) => cs.getPropertyValue(v).trim() || fb;
    const bg = col('--bg', '#fff'), fg = col('--fg', '#000'), acc = col('--accent', '#06c'), dim = col('--fg-dim', '#666'), head = col('--panel-title-active', '#f5cc84'), line = col('--border', '#ccc');
    let s = `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${hh}" viewBox="0 0 ${w} ${hh}" font-family="Segoe UI, Arial, sans-serif" font-size="11"><rect width="100%" height="100%" fill="${bg}"/>`;
    const find = (k) => dg.tables.find((t) => keyOfT(t) === k);
    for (const { from, to, fk } of edges()) {
      const child = find(from), parent = find(to);
      const rel = D.relationPath(child, parent, anchorY(child, fk.columns[0].child), anchorY(parent, fk.columns[0].parent));
      const m = D.endMarks(rel);
      s += `<path d="${rel.d}" fill="none" stroke="${dim}" stroke-width="1.2"/><path d="${m.fk}" fill="none" stroke="${dim}"/><path d="${m.key}" fill="none" stroke="${dim}"/>`;
    }
    for (const t of dg.tables) {
      const v = viewOf(t), cols = D.visibleColumns(infoOf(t).cols, v), height = D.boxHeight(infoOf(t).cols, v);
      s += `<rect x="${t.x}" y="${t.y}" width="${D.BOX_W}" height="${height}" fill="${bg}" stroke="${acc}"/><rect x="${t.x}" y="${t.y}" width="${D.BOX_W}" height="${D.HEAD_H}" fill="${head}" stroke="${acc}"/><text x="${t.x + 6}" y="${t.y + 15}" fill="${fg}" font-weight="bold">${esc(`${t.schema}.${t.name}`)}</text>`;
      cols.forEach((c, i) => { s += `<text x="${t.x + 22}" y="${t.y + D.HEAD_H + i * D.ROW_H + 13}" fill="${fg}">${esc(D.columnLabel(c, v))}</text>` + (c.pk ? `<text x="${t.x + 6}" y="${t.y + D.HEAD_H + i * D.ROW_H + 13}" fill="${acc}">★</text>` : c.fk ? `<text x="${t.x + 6}" y="${t.y + D.HEAD_H + i * D.ROW_H + 13}" fill="${dim}">☆</text>` : ''); });
    }
    void line;
    return { svg: s + '</svg>', w, h: hh };
  }

  async function copyImage() {
    if (!dg.tables.length) { toast('O diagrama está vazio.', 'warning'); return; }
    const { svg: text, w, h: hh } = toSvgText();
    try {
      const img = new Image();
      const url = URL.createObjectURL(new Blob([text], { type: 'image/svg+xml;charset=utf-8' }));
      await new Promise((res, rej) => { img.onload = res; img.onerror = () => rej(new Error('Não foi possível renderizar o diagrama.')); img.src = url; });
      const cv = document.createElement('canvas'); cv.width = w * 2; cv.height = hh * 2;
      const ctx = cv.getContext('2d'); ctx.scale(2, 2); ctx.drawImage(img, 0, 0);
      URL.revokeObjectURL(url);
      const blob = await new Promise((res) => cv.toBlob(res, 'image/png'));
      await navigator.clipboard.write([new ClipboardItem({ 'image/png': blob })]);
      toast('Diagrama copiado como imagem.', 'ok');
    } catch {
      await copyText(text);
      toast('A área de transferência não aceita imagens aqui: o SVG do diagrama foi copiado como texto.', 'warning', 6000);
    }
  }

  // ---- teclado ----
  view.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') { e.preventDefault(); save(); }
    else if (e.key === 'Delete') { e.preventDefault(); if (relSel) relationMenu({ preventDefault() {}, clientX: 200, clientY: 200 }, relSel); else removeSelected(e.shiftKey); }
    else if ((e.ctrlKey || e.metaKey) && (e.key === '+' || e.key === '=')) { e.preventDefault(); setZoom(D.nextZoom(dg.zoom, 1)); }
    else if ((e.ctrlKey || e.metaKey) && e.key === '-') { e.preventDefault(); setZoom(D.nextZoom(dg.zoom, -1)); }
  });
  view.addEventListener('wheel', (e) => { if (e.ctrlKey) { e.preventDefault(); setZoom(D.nextZoom(dg.zoom, e.deltaY < 0 ? 1 : -1)); } }, { passive: false });
  view.addEventListener('mousedown', (e) => { if (e.target === view || e.target === canvas || e.target === boxes) { sel = null; relSel = null; draw(); } });

  doc = await studio.openDocument({
    id: `diagram:${server.id || server.name}:${db}:${name || `novo-${Date.now()}`}`, title: titleText(), icon: 'diagram',
    render: async (container, d) => {
      doc = d; container.append(root);
      try { await refreshInfo(false); } catch (e) { showError(e); }
      if (dg.tables.length && !name) arrange(false);
      draw();
      if (!name) {
        // diagrama novo: abre o diálogo Adicionar Tabela, como o SSMS
        setTimeout(() => addTableDialog(), 50);
      }
    },
    onClose: async () => {
      if (!dirty) return true;
      const r = await confirmBox(`Salvar as alterações no diagrama "${diagramName || 'Diagrama1'}"?`, 'cas Management Studio', ['Sim', 'Não', 'Cancelar']);
      if (r === 'Sim') return !!(await save());
      return r === 'Não';
    },
  });
  return doc;
}

export { errText, alertBox };
