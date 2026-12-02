// Diálogos do Pesquisador de Objetos: filtro, dependências, excluir objeto, novo índice, executar procedimento.
import { h, icon, showDialog, simpleTable, field, input, select, checkbox, radio, button, clear, errText, groupBox } from './ui.js';
import { studio } from './studio.js';
import { qn, q2 } from './sql.js';
import * as M from './explorer-meta.js';
import * as S from './explorer-sql.js';

// ---------------------------------------------------------------------------------------------
// Configurações de Filtro. Resolve: filtro | false (limpar) | null (cancelar).
export async function filterDialog(title, cols, current) {
  const cur = current || {};
  const rows = [];
  const mk = (key, label, ops) => {
    const op = select(ops, cur[key]?.op || ops[0][0], { style: 'width:130px' });
    const val = input(cur[key]?.value || '', { style: 'flex:1' });
    rows.push({ key, op, val });
    return h('div', { class: 'oe-frow' }, h('label', { class: 'lbl', style: 'width:110px' }, label), op, val);
  };
  const body = [];
  if (cols.includes('name')) body.push(mk('name', 'Nome', M.TEXT_OPS));
  if (cols.includes('schema')) body.push(mk('schema', 'Esquema', M.TEXT_OPS));
  if (cols.includes('owner')) body.push(mk('owner', 'Proprietário', M.TEXT_OPS));
  let created = null;
  if (cols.includes('created')) {
    const op = select(M.DATE_OPS, cur.created?.op || 'eq', { style: 'width:130px' });
    const v1 = input(cur.created?.value || '', { type: 'date', style: 'flex:1' });
    const v2 = input(cur.created?.value2 || '', { type: 'date', style: 'flex:1' });
    const sync = () => { v2.hidden = op.value !== 'between'; };
    op.onchange = sync; sync();
    created = { op, v1, v2 };
    body.push(h('div', { class: 'oe-frow' }, h('label', { class: 'lbl', style: 'width:110px' }, 'Data de criação'), op, v1, v2));
  }
  const collect = () => {
    const f = {};
    for (const r of rows) f[r.key] = { op: r.op.value, value: r.val.value };
    if (created) f.created = { op: created.op.value, value: created.v1.value, value2: created.v2.value };
    return f;
  };
  const r = await showDialog({
    title: `Configurações de Filtro - ${title}`, icon: 'filter', width: 560, resizable: false,
    content: h('div', { class: 'form oe-filter' }, h('div', { class: 'oe-hint' }, 'Mostrar somente os itens em que:'), ...body,
      h('div', { class: 'oe-hint' }, 'O filtro só afeta o Pesquisador de Objetos. Nome, esquema e proprietário aceitam texto literal (os caracteres % e _ não são curingas).')),
    buttons: [{ text: 'OK', primary: true, onClick: () => collect() }, { text: 'Limpar Filtro', onClick: () => 'clear' }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (r === 'clear') return false;
  return r && r !== true ? r : null;
}

// ---------------------------------------------------------------------------------------------
// Dependências
export async function loadDependencies(server, db, target) {
  const [mods, tabs, fks] = await studio.queryAll(server, [S.sqlModulesAll(), S.sqlTablesAll(), S.sqlFkAll()].join(';\n'), { db });
  const objects = [...mods.map((r) => ({ ...r, type: S.TYPE_CODE_LABEL[String(r.type).trim()] || r.type })),
    ...tabs.map((r) => ({ ...r, type: S.TYPE_CODE_LABEL[String(r.type).trim()] || r.type }))];
  return S.findDependencies(target, objects, fks);
}

export async function dependenciesDialog(sel) {
  const { server, db } = sel;
  const target = { schema: sel.schema, name: sel.name };
  const name = q2(sel.schema, sel.name);
  let data;
  const table = simpleTable([
    { title: 'Nome', width: 220, render: (r) => h('span', null, icon(S.TYPE_ICON[r.type] || 'file'), ' ', `${r.schema}.${r.name}`) },
    { title: 'Tipo', width: 150, key: 'type' }, { title: 'Motivo', key: 'reason' }], [], { height: 260 });
  const r1 = radio('oe-dep', `Objetos que dependem de ${name}`, true);
  const r2 = radio('oe-dep', `Objetos dos quais ${name} depende`);
  const show = () => table.setRows(r1.checked ? data.dependents : data.dependsOn);
  r1.input.onchange = show; r2.input.onchange = show;
  await showDialog({
    title: `Dependências de Objeto - ${sel.name}`, icon: 'diagram', width: 640, resizable: true,
    content: (body, dlg) => {
      body.append(h('div', { class: 'form' }, r1, r2, table, h('div', { class: 'oe-hint' },
        'Calculado a partir das chaves estrangeiras e do texto dos módulos do banco (o casSQL não mantém sys.sql_expression_dependencies). Referências dinâmicas (SQL em texto) não são detectadas.')));
      dlg.setStatus('Calculando dependências...', 'busy');
      return loadDependencies(server, db, target).then((d) => { data = d; show(); dlg.setStatus(`${d.dependents.length} dependente(s); depende de ${d.dependsOn.length} objeto(s).`); })
        .catch((e) => dlg.setStatus(errText(e), 'error'));
    },
    buttons: [{ text: 'Fechar', primary: true }],
  }).result;
}

// ---------------------------------------------------------------------------------------------
// Excluir Objeto. items: [{sel, sql}] → Promise<true|null>; onDelete(item) executa a exclusão de um item.
export async function deleteDialog(items, onDelete, opts = {}) {
  const rows = items.map((it) => ({ ...it, owner: it.sel.extra?.owner || (it.sel.schema ? 'dbo' : ''), msg: '' }));
  const table = simpleTable([
    { title: 'Nome do Objeto', width: 200, render: (r) => h('span', null, icon(r.sel.node?.d.icon || 'file'), ' ', r.sel.schema && !['column', 'index', 'key', 'constraint', 'trigger', 'statistic'].includes(r.sel.kind) ? `${r.sel.schema}.${r.sel.name}` : r.sel.name) },
    { title: 'Tipo de Objeto', width: 160, render: (r) => S.KIND_LABEL[r.sel.kind] || r.sel.kind },
    { title: 'Proprietário', width: 90, key: 'owner' }, { title: 'Mensagem', render: (r) => r.msg }], rows, { height: 190 });
  const dep = h('div', { class: 'oe-hint oe-depbox' });
  const kinds = items.map((i) => S.KIND_LABEL[i.sel.kind] || i.sel.kind);
  const refresh = () => table.setRows(rows);
  const res = await showDialog({
    title: 'Excluir Objeto', icon: 'delete', width: 640, resizable: true, server: opts.server, db: opts.db,
    content: h('div', { class: 'form' }, h('div', null, 'Os objetos abaixo serão excluídos. Esta operação não pode ser desfeita.'), table, dep,
      opts.extra || null),
    script: async () => rows.map((r) => r.sql).filter(Boolean).join(';\nGO\n') + ';\n',
    buttons: [
      { text: 'OK', primary: true, onClick: async (dlg) => {
        dlg.setBusy(true);
        let failed = 0;
        for (const r of rows) {
          if (r.done) continue;
          try { await onDelete(r); r.done = true; r.msg = 'Excluído.'; } catch (e) { failed++; r.msg = errText(e); }
          refresh();
        }
        dlg.setBusy(false);
        if (failed) { dlg.setStatus(`${failed} objeto(s) não puderam ser excluídos. Veja a coluna Mensagem.`, 'error'); return false; }
        return true;
      } },
      { text: 'Mostrar Dependências', onClick: async (dlg) => {
        const only = rows.filter((r) => ['table', 'view', 'procedure', 'function', 'synonym', 'sequence'].includes(r.sel.kind));
        if (!only.length) { dep.textContent = 'Dependências só são calculadas para tabelas, exibições, procedimentos, funções, sinônimos e sequências.'; return false; }
        dep.textContent = 'Calculando...';
        const lines = [];
        for (const r of only) {
          const d = await loadDependencies(r.sel.server, r.sel.db, { schema: r.sel.schema, name: r.sel.name });
          lines.push(`${r.sel.schema}.${r.sel.name}: ` + (d.dependents.length ? 'usado por ' + d.dependents.map((x) => `${x.schema}.${x.name}`).join(', ') : 'nenhum objeto depende dele'));
        }
        dep.textContent = lines.join('\n');
        dep.style.whiteSpace = 'pre-wrap';
        return false;
      } },
      { text: 'Cancelar', cancel: true }],
  }).result;
  void kinds;
  return res === true ? true : null;
}

// ---------------------------------------------------------------------------------------------
// Novo Índice
export async function newIndexDialog(server, db, schema, table) {
  let cols = [];
  try { cols = await studio.query(server, M.sqlColumns(schema, table), { db }); } catch (e) { return alertErr(e); }
  const state = cols.map((c) => ({ name: c.name, type: M.columnType(c), key: false, desc: false, inc: false, ok: !/^(text|ntext|image|xml|sql_variant|geography|geometry)$/i.test(c.type_name) }));
  const name = input(`IX_${table}_`, { style: 'width:100%' });
  const kind = select([['nc', 'Não clusterizado'], ['c', 'Clusterizado']], 'nc');
  const uniq = checkbox('Exclusivo', false);
  const ff = input('', { type: 'number', min: 1, max: 100, style: 'width:90px', placeholder: 'padrão' });
  const flt = input('', { style: 'width:100%', placeholder: 'Ex.: Ativo = 1 (opcional, índice filtrado)' });
  const body = h('tbody');
  const draw = () => {
    clear(body);
    state.forEach((c, i) => {
      const k = h('input', { type: 'checkbox', checked: c.key, disabled: !c.ok, onchange: (e) => { c.key = e.target.checked; if (c.key) { c.inc = false; } draw(); } });
      const d = h('input', { type: 'checkbox', checked: c.desc, disabled: !c.key, onchange: (e) => { c.desc = e.target.checked; } });
      const n = h('input', { type: 'checkbox', checked: c.inc, disabled: c.key || !c.ok, onchange: (e) => { c.inc = e.target.checked; } });
      body.append(h('tr', null, h('td', null, k), h('td', null, d), h('td', null, n), h('td', null, c.name), h('td', null, c.type),
        h('td', null, h('button', { class: 'btn', title: 'Subir', disabled: i === 0, onclick: () => { [state[i - 1], state[i]] = [state[i], state[i - 1]]; draw(); } }, '↑'),
          h('button', { class: 'btn', title: 'Descer', disabled: i === state.length - 1, onclick: () => { [state[i + 1], state[i]] = [state[i], state[i + 1]]; draw(); } }, '↓'))));
    });
  };
  draw();
  const grid = h('div', { class: 'stable-wrap', style: 'height:230px' }, h('table', { class: 'stable' },
    h('thead', null, h('tr', null, ['Chave', 'Decrescente', 'Incluída', 'Nome da coluna', 'Tipo', 'Ordem'].map((t) => h('th', null, t)))), body));
  const build = () => S.createIndexSql({
    schema, table, name: name.value, clustered: kind.value === 'c', unique: uniq.checked, keys: state.filter((c) => c.key).map((c) => ({ name: c.name, desc: c.desc })),
    included: state.filter((c) => c.inc).map((c) => c.name), filter: flt.value, fillfactor: ff.value,
  });
  const r = await showDialog({
    title: `Novo Índice - ${q2(schema, table)}`, icon: 'index', width: 720, height: 560, server, db,
    content: h('div', { class: 'form' }, field('Nome do índice', name), h('div', { class: 'oe-frow' }, field('Tipo de índice', kind), uniq, field('Fator de preenchimento (%)', ff)),
      h('div', { class: 'lbl' }, 'Colunas (marque as de chave; a ordem da lista define a ordem das chaves):'), grid, field('Filtro (WHERE)', flt)),
    script: async () => build() + ';\n',
    buttons: [{ text: 'OK', primary: true, onClick: async (dlg) => {
      const sql = build();
      dlg.setBusy(true); dlg.setStatus('Criando índice...', 'busy');
      try { await studio.exec(server, sql, { db }); } finally { dlg.setBusy(false); }
      studio.emit('objects-changed', { server, db, folder: 'tables' });
      return true;
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
  return r === true;
}

function alertErr(e) { return import('./ui.js').then((u) => u.showError(e)); }

// ---------------------------------------------------------------------------------------------
// Executar Procedimento Armazenado
export async function execProcDialog(server, db, schema, name) {
  const rows = await studio.query(server, M.sqlParams(schema, name), { db });
  const params = rows.map((r) => ({
    name: r.name, type: M.columnType({ type_name: r.type_name, max_length: r.max_length, precision: r.precision, scale: r.scale, is_user_defined: r.is_user_defined }),
    isOutput: M.isTrue(r.is_output), hasDefault: M.isTrue(r.has_default_value), isNull: false, value: '',
  }));
  const body = h('tbody');
  params.forEach((p) => {
    const nul = h('input', { type: 'checkbox', onchange: (e) => { p.isNull = e.target.checked; val.disabled = p.isNull; } });
    const val = h('input', { class: 'inp', style: 'width:100%', oninput: (e) => { p.value = e.target.value; } });
    body.append(h('tr', null, h('td', null, p.name), h('td', null, p.type), h('td', null, p.isOutput ? 'Sim' : 'Não'), h('td', null, nul), h('td', null, val)));
  });
  const grid = h('div', { class: 'stable-wrap', style: 'height:260px' }, h('table', { class: 'stable' },
    h('thead', null, h('tr', null, ['Parâmetro', 'Tipo de Dados', 'Saída', 'Passar Valor Nulo', 'Valor'].map((t) => h('th', null, t)))), body));
  const build = () => S.execProcSql(db, schema, name, params);
  const r = await showDialog({
    title: `Executar Procedimento - ${q2(schema, name)}`, icon: 'execute', width: 700, height: 440, server, db,
    content: h('div', { class: 'form' }, params.length ? grid : h('div', { class: 'oe-hint' }, 'Este procedimento não tem parâmetros.'),
      h('div', { class: 'oe-hint' }, 'Parâmetros com padrão e valor em branco são omitidos da chamada.')),
    script: async () => build(),
    buttons: [{ text: 'OK', primary: true, onClick: () => true }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (r === true) await studio.openQuery({ server, db, text: build(), execute: true, title: `Executar ${name}` });
}

export { groupBox, button, qn };
