// Diálogos do Designer de Tabela: Relações de Chave Estrangeira, Índices/Chaves, Restrições de Verificação.
// Cada diálogo edita uma cópia do modelo (designer-diff.js) e só aplica ao clicar OK.
import { studio } from './studio.js';
import { h, showDialog, field, input, select, checkbox, clear, button, icon, confirmBox } from './ui.js';
import { clone, setPrimaryKey } from './designer-diff.js';
import { loadColumns } from './scripting-meta.js';
import { q2, qs } from './sql.js';

const RULES = [[0, 'Nenhuma Ação'], [1, 'Cascata'], [2, 'Definir Nulo'], [3, 'Definir Padrão']];

/** Lista à esquerda + formulário à direita. api: {label(it), make(), form(it, box, refresh), remove?(it)} */
function masterDetail(items, api, addText) {
  const list = h('div', { class: 'dsg-md-list' });
  const form = h('div', { class: 'dsg-md-form' });
  let sel = items[0] || null;
  const refreshList = () => {
    clear(list);
    for (const it of items) list.append(h('div', { class: 'dsg-md-item' + (it === sel ? ' sel' : ''), onclick: () => { sel = it; refreshList(); renderForm(); } }, icon(api.icon || 'key'), h('span', null, api.label(it))));
    if (!items.length) list.append(h('div', { class: 'hint', style: 'padding:6px' }, 'Nenhum item.'));
  };
  const renderForm = () => {
    clear(form);
    if (sel) api.form(sel, form, refreshList);
    else form.append(h('div', { class: 'hint', style: 'padding:10px' }, 'Selecione um item ou adicione um novo.'));
  };
  const add = button(addText || 'Adicionar', () => { const n = api.make(); items.push(n); sel = n; refreshList(); renderForm(); });
  const del = button('Excluir', () => { if (!sel) return; items.splice(items.indexOf(sel), 1); sel = items[0] || null; refreshList(); renderForm(); });
  refreshList(); renderForm();
  return h('div', { class: 'dsg-md' }, h('div', { class: 'dsg-md-left' }, h('div', { class: 'dsg-md-head' }, 'Selecionado(a):'), list, h('div', { class: 'dsg-md-btns' }, add, del)), form);
}

const colNames = (m) => m.columns.filter((c) => c.name.trim()).map((c) => c.name);

// ---------------------------------------------------------------------------------------------
export async function relationsDialog(server, db, model) {
  const work = clone(model);
  const tables = (await studio.query(server, `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.tables ORDER BY 1, 2`, { db })).map((r) => `${r.s}.${r.name}`);
  const self = `${work.schema}.${work.name}`;
  if (!tables.includes(self)) tables.unshift(self);
  const refCols = new Map([[self, colNames(work)]]);
  const colsOf = async (t) => {
    if (!refCols.has(t)) { const [s, n] = [t.slice(0, t.indexOf('.')), t.slice(t.indexOf('.') + 1)]; refCols.set(t, (await loadColumns(server, db, s, n)).map((c) => c.name)); }
    return refCols.get(t);
  };
  let n = work.foreignKeys.length;
  const content = masterDetail(work.foreignKeys, {
    icon: 'fkey', label: (f) => f.name,
    make: () => ({ name: `FK_${work.name}_${++n}`, refSchema: work.schema, refTable: work.name, columns: [{ name: '', refName: '' }], onDelete: 0, onUpdate: 0, disabled: false, notTrusted: false }),
    form(f, box, refresh) {
      const name = input(f.name, { oninput: () => { f.name = name.value; refresh(); } });
      const refKey = `${f.refSchema}.${f.refTable}`;
      const refSel = select(tables, refKey, { onchange: async () => { const t = refSel.value; f.refSchema = t.slice(0, t.indexOf('.')); f.refTable = t.slice(t.indexOf('.') + 1); f.columns = f.columns.map((c) => ({ ...c, refName: '' })); draw(); } });
      const rows = h('div', { class: 'dsg-fk-cols' });
      const draw = async () => {
        clear(rows);
        const pk = colNames(work), rc = await colsOf(`${f.refSchema}.${f.refTable}`);
        rows.append(h('div', { class: 'dsg-fk-head' }, h('span', null, 'Coluna de chave estrangeira'), h('span', null, 'Coluna referenciada')));
        f.columns.forEach((c, i) => {
          const a = select([['', '(escolher)'], ...pk], c.name, { onchange: () => { c.name = a.value; } });
          const b = select([['', '(escolher)'], ...rc], c.refName, { onchange: () => { c.refName = b.value; } });
          rows.append(h('div', { class: 'dsg-fk-row' }, a, b, h('button', { class: 'btn', title: 'Remover', onclick: () => { f.columns.splice(i, 1); draw(); } }, '−')));
        });
        rows.append(h('button', { class: 'btn', onclick: () => { f.columns.push({ name: '', refName: '' }); draw(); } }, '+ Coluna'));
      };
      draw();
      const upd = select(RULES, f.onUpdate, { onchange: () => { f.onUpdate = Number(upd.value); } });
      const del = select(RULES, f.onDelete, { onchange: () => { f.onDelete = Number(del.value); } });
      const chk = checkbox('Verificar dados existentes ao criar ou reabilitar', !f.notTrusted, { onchange: () => { f.notTrusted = !chk.checked; } });
      const enf = checkbox('Impor restrição de chave estrangeira', !f.disabled, { onchange: () => { f.disabled = !enf.checked; } });
      box.append(h('div', { class: 'form' }, field('Nome', name), field('Tabela referenciada', refSel), h('div', { class: 'lbl' }, 'Colunas'), rows,
        field('Regra de UPDATE', upd), field('Regra de DELETE', del), chk, enf));
    },
  }, 'Adicionar');
  const ok = await showDialog({
    title: `Relações de Chave Estrangeira - ${model.name || 'tabela'}`, icon: 'fkey', width: 720, height: 480, content,
    buttons: [{ text: 'Fechar', primary: true, onClick: () => {
      for (const f of work.foreignKeys) if (!f.columns.length || f.columns.some((c) => !c.name || !c.refName)) throw new Error(`Complete as colunas da relação ${f.name}.`);
      return true;
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (ok) model.foreignKeys = work.foreignKeys;
  return !!ok;
}

// ---------------------------------------------------------------------------------------------
export async function indexesDialog(model) {
  const work = clone(model);
  let n = 0;
  const kindOf = (i) => (i.isPk ? 'pk' : i.isUq ? 'uq' : 'ix');
  const content = masterDetail(work.indexes, {
    icon: 'index', label: (i) => `${i.name || '(sem nome)'} (${i.isPk ? 'Chave primária' : i.isUq ? 'Chave exclusiva' : 'Índice'})`,
    make: () => ({ name: `IX_${work.name}_${++n}`, clustered: false, unique: false, isPk: false, isUq: false, disabled: false, filter: null, fillFactor: 0, keys: [{ name: colNames(work)[0] || '', desc: false }], includes: [] }),
    form(ix, box, refresh) {
      const name = input(ix.name, { oninput: () => { ix.name = name.value; refresh(); } });
      const kind = select([['ix', 'Índice'], ['uq', 'Chave exclusiva'], ['pk', 'Chave primária']], kindOf(ix), { onchange: () => {
        ix.isPk = kind.value === 'pk'; ix.isUq = kind.value === 'uq'; if (kind.value !== 'ix') ix.unique = true; refresh(); draw();
      } });
      const cl = checkbox('É clusterizado', ix.clustered, { onchange: () => { ix.clustered = cl.checked; } });
      const un = checkbox('É exclusivo', ix.unique, { onchange: () => { ix.unique = un.checked; } });
      const ff = input(ix.fillFactor || '', { type: 'number', min: 0, max: 100, onchange: () => { ix.fillFactor = Number(ff.value) || 0; } });
      const flt = input(ix.filter || '', { placeholder: 'ex.: ([Ativo]=(1))', onchange: () => { ix.filter = flt.value.trim() || null; } });
      const keys = h('div', { class: 'dsg-fk-cols' });
      const inc = h('div', { class: 'dsg-inc' });
      const draw = () => {
        un.input.disabled = ix.isPk || ix.isUq;
        flt.disabled = ix.isPk || ix.isUq;
        clear(keys); clear(inc);
        keys.append(h('div', { class: 'dsg-fk-head' }, h('span', null, 'Coluna'), h('span', null, 'Ordem')));
        ix.keys.forEach((k, i) => {
          const a = select(colNames(work), k.name, { onchange: () => { k.name = a.value; } });
          const o = select([['ASC', 'Crescente'], ['DESC', 'Decrescente']], k.desc ? 'DESC' : 'ASC', { onchange: () => { k.desc = o.value === 'DESC'; } });
          keys.append(h('div', { class: 'dsg-fk-row' }, a, o, h('button', { class: 'btn', onclick: () => { ix.keys.splice(i, 1); draw(); } }, '−')));
        });
        keys.append(h('button', { class: 'btn', onclick: () => { ix.keys.push({ name: colNames(work).find((c) => !ix.keys.some((k) => k.name === c)) || '', desc: false }); draw(); } }, '+ Coluna'));
        if (!ix.isPk && !ix.isUq) {
          inc.append(h('div', { class: 'lbl' }, 'Colunas incluídas'));
          for (const c of colNames(work)) {
            const cb = checkbox(c, ix.includes.includes(c), { onchange: () => { cb.checked ? ix.includes.push(c) : (ix.includes = ix.includes.filter((x) => x !== c)); } });
            inc.append(cb);
          }
        }
      };
      draw();
      box.append(h('div', { class: 'form' }, field('Nome', name), field('Tipo', kind), h('div', { class: 'lbl' }, 'Colunas'), keys, cl, un, field('Fator de preenchimento', ff), field('Filtro', flt), inc));
    },
  }, 'Adicionar');
  const ok = await showDialog({
    title: `Índices/Chaves - ${model.name || 'tabela'}`, icon: 'index', width: 720, height: 520, content,
    buttons: [{ text: 'Fechar', primary: true, onClick: () => {
      if (work.indexes.filter((i) => i.isPk).length > 1) throw new Error('Só pode haver uma chave primária.');
      if (work.indexes.filter((i) => i.clustered).length > 1) throw new Error('Só pode haver um índice clusterizado.');
      for (const i of work.indexes) if (!i.name.trim() || !i.keys.length || i.keys.some((k) => !k.name)) throw new Error(`Complete o nome e as colunas de ${i.name || 'um índice'}.`);
      return true;
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (!ok) return false;
  const pk = work.indexes.find((i) => i.isPk);
  model.indexes = work.indexes;
  if (pk) { const names = pk.keys.map((k) => k.name); for (const c of model.columns) if (names.includes(c.name)) c.nullable = false; }
  return true;
}

// ---------------------------------------------------------------------------------------------
export async function checksDialog(model) {
  const work = clone(model);
  let n = 0;
  const content = masterDetail(work.checks, {
    icon: 'constraint', label: (c) => c.name || '(sem nome)',
    make: () => ({ name: `CK_${work.name}_${++n}`, definition: '', disabled: false, notTrusted: false }),
    form(c, box, refresh) {
      const name = input(c.name, { oninput: () => { c.name = name.value; refresh(); } });
      const expr = h('textarea', { class: 'inp', rows: 5, value: c.definition, spellcheck: false, oninput: () => { c.definition = expr.value; } });
      const chk = checkbox('Verificar dados existentes ao criar ou reabilitar', !c.notTrusted, { onchange: () => { c.notTrusted = !chk.checked; } });
      const enf = checkbox('Impor restrição', !c.disabled, { onchange: () => { c.disabled = !enf.checked; } });
      box.append(h('div', { class: 'form' }, field('Nome', name), h('div', { class: 'lbl' }, 'Expressão (ex.: [Saldo] >= 0)'), expr, chk, enf));
    },
  }, 'Adicionar');
  const ok = await showDialog({
    title: `Restrições de Verificação - ${model.name || 'tabela'}`, icon: 'constraint', width: 640, height: 420, content,
    buttons: [{ text: 'Fechar', primary: true, onClick: () => {
      for (const c of work.checks) if (!c.name.trim() || !c.definition.trim()) throw new Error('Toda restrição precisa de nome e expressão.');
      return true;
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (ok) model.checks = work.checks;
  return !!ok;
}

/** Propriedades da tabela: nome, esquema, descrição. */
export async function tablePropsDialog(server, db, model) {
  const schemas = (await studio.query(server, 'SELECT name FROM sys.schemas ORDER BY name', { db })).map((r) => r.name).filter((s) => !['sys', 'INFORMATION_SCHEMA', 'guest'].includes(s));
  const name = input(model.name), schema = select(schemas.includes(model.schema) ? schemas : [model.schema, ...schemas], model.schema);
  const desc = h('textarea', { class: 'inp', rows: 4, value: model.description || '', spellcheck: false });
  const ok = await showDialog({
    title: 'Propriedades', icon: 'properties', width: 460, resizable: false,
    content: h('div', { class: 'form' }, field('Nome', name), field('Esquema', schema), h('div', { class: 'lbl' }, 'Descrição'), desc),
    buttons: [{ text: 'OK', primary: true, onClick: () => { if (!name.value.trim()) throw new Error('Informe o nome da tabela.'); return true; } }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (!ok) return false;
  model.name = name.value.trim(); model.schema = schema.value; model.description = desc.value;
  return true;
}

export { confirmBox, setPrimaryKey, q2, qs };
