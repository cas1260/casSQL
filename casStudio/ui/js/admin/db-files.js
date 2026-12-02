// Páginas Arquivos / Grupos de Arquivos / Opções, compartilhadas por Novo Banco de Dados e Propriedades. Dono: ADMIN-DB.
import { h, clear, showDialog, alertBox, checkbox, radio, numberInput, select, propertyGrid, button } from '../ui.js';
import * as S from './db-sql.js';
import { COMPAT_LEVELS, compatOptions, RECOVERY, dirOf, baseOf, pathField, note, row as frow, num } from './db-common.js';
import { editGrid } from './db-ui.js';

export const growthText = (f) => (f.growthMode === 'none' || !Number(f.growth) ? 'Nenhum'
  : `Em ${f.growth} ${f.growthMode === 'percent' ? 'por cento' : 'MB'}, ${f.maxMB == null ? 'Ilimitado' : `Limitado a ${f.maxMB} MB`}`);
const TYPE_TEXT = { ROWS: 'Dados de Linhas', LOG: 'Log' };

/** Alterar Crescimento Automático. Muda f no lugar; resolve true se confirmado. */
export function growthDialog(f) {
  const enable = checkbox('Habilitar Crescimento Automático', f.growthMode !== 'none' && Number(f.growth) > 0);
  const byPct = radio('g', 'Em porcentagem', f.growthMode === 'percent');
  const byMB = radio('g', 'Em megabytes', f.growthMode !== 'percent');
  const gv = numberInput(f.growth || (f.growthMode === 'percent' ? 10 : 64), { min: 1, max: 100000 });
  const lim = radio('m', 'Limitado a (MB)', f.maxMB != null);
  const unl = radio('m', 'Ilimitado', f.maxMB == null);
  const mv = numberInput(f.maxMB ?? Math.max(1, num(f.sizeMB, 8) * 10), { min: 1 });
  const sync = () => {
    const on = enable.checked;
    [byPct.input, byMB.input, gv, lim.input, unl.input].forEach((x) => (x.disabled = !on));
    mv.disabled = !on || !lim.checked;
  };
  [enable, byPct, byMB, lim, unl].forEach((x) => x.input.addEventListener('change', sync));
  sync();
  return showDialog({
    title: `Alterar Crescimento Automático de ${f.name}`, icon: 'database', width: 460, resizable: false,
    content: h('div', { class: 'adb-pad' }, enable,
      h('fieldset', { class: 'adb-section' }, h('legend', null, 'Crescimento do Arquivo'), byPct, byMB, h('div', { class: 'adb-inline' }, 'Valor:', gv)),
      h('fieldset', { class: 'adb-section' }, h('legend', null, 'Tamanho Máximo do Arquivo'), h('div', { class: 'adb-inline' }, lim, mv), unl)),
    buttons: [{
      text: 'OK', primary: true, onClick: () => {
        if (enable.checked) {
          const g = Number(gv.value);
          if (!(g > 0) || (byPct.checked && g > 100)) throw new Error(byPct.checked ? 'A porcentagem deve estar entre 1 e 100.' : 'O crescimento deve ser maior que zero.');
          if (lim.checked && !(Number(mv.value) >= num(f.sizeMB))) throw new Error('O tamanho máximo não pode ser menor que o tamanho inicial.');
          f.growthMode = byPct.checked ? 'percent' : 'mb'; f.growth = g; f.maxMB = lim.checked ? Number(mv.value) : null;
        } else { f.growthMode = 'none'; f.growth = 0; if (lim.checked) f.maxMB = Number(mv.value); }
      },
    }, { text: 'Cancelar', cancel: true }],
  }).result.then((r) => !!r);
}

/** Linha de arquivo nova. */
export function newFile(st, type) {
  const d = st.defaults;
  const n = st.files.filter((f) => f.type === type).length;
  const base = type === 'LOG' ? `${st.name || 'banco'}_log${n ? n + 1 : ''}` : `${st.name || 'banco'}${n ? '_' + (n + 1) : ''}`;
  return { name: base, type, filegroup: type === 'LOG' ? null : 'PRIMARY', sizeMB: 8, growthMode: 'mb', growth: type === 'LOG' ? 64 : 64, maxMB: null,
    path: type === 'LOG' ? d.logPath : d.dataPath, fileName: base + (type === 'LOG' ? '.ldf' : n ? '.ndf' : '.mdf'), _new: true, _auto: true };
}

/** Linha vinda de master_files/database_files. */
export function fileFromRow(r) {
  const pages = (v) => (Number(v) * 8) / 1024;
  const pct = Number(r.is_percent_growth) === 1 || r.is_percent_growth === true;
  const g = Number(r.growth);
  const max = Number(r.max_size);
  const type = String(r.type_desc).toUpperCase() === 'LOG' ? 'LOG' : 'ROWS';
  const f = {
    id: Number(r.file_id), name: r.name, type, filegroup: type === 'LOG' ? null : r.fg || 'PRIMARY', sizeMB: pages(r.size),
    growthMode: !g ? 'none' : pct ? 'percent' : 'mb', growth: !g ? 0 : pct ? g : pages(g), maxMB: max > 0 ? pages(max) : null,
    path: dirOf(r.physical_name), fileName: baseOf(r.physical_name), physical: r.physical_name,
  };
  f.sizeMB = Math.round(f.sizeMB * 100) / 100; f.growth = Math.round(f.growth * 100) / 100; if (f.maxMB != null) f.maxMB = Math.round(f.maxMB * 100) / 100;
  f._orig = { name: f.name, sizeMB: f.sizeMB, growthMode: f.growthMode, growth: f.growth, maxMB: f.maxMB };
  return f;
}

export function filesPage(c, st, mode) {
  const isNew = mode === 'new';
  const grid = editGrid([
    { title: 'Nome Lógico', width: 130, key: 'name', kind: 'text' },
    { title: 'Tipo de Arquivo', width: 110, kind: 'ro', render: (r) => TYPE_TEXT[r.type] },
    { title: 'Grupo de Arquivos', width: 120, key: 'filegroup', kind: 'select', editable: (r) => r._new && r.type !== 'LOG', options: () => st.filegroups.map((g) => g.name),
      render: (r) => r.filegroup || '' },
    { title: 'Tamanho Inicial (MB)', width: 90, key: 'sizeMB', kind: 'number', step: 1, editable: (r) => r._new || !isNew },
    { title: 'Crescimento Automático / Tamanho Máximo', width: 230, kind: 'node', render: (r) => h('div', { class: 'adb-path' }, h('span', { class: 'adb-ro adb-grow' }, growthText(r)),
      h('button', { class: 'btn adb-dots', title: 'Alterar crescimento automático', onclick: async () => { if (await growthDialog(r)) grid.draw(); } }, '...')) },
    { title: 'Caminho', width: 230, kind: 'node', render: (r) => (r._new ? pathField(r.path, { folder: true, title: 'Selecionar Pasta', onChange: (v) => { r.path = v; } }) : h('span', { class: 'adb-ro' }, r.path)) },
    { title: 'Nome do Arquivo', width: 140, key: 'fileName', kind: 'text', editable: (r) => !!r._new },
  ], st.files, { height: 230, onSelect: () => update(), onChange: (r, col) => { if (col.key === 'name') r._auto = false; } });
  const add = (type) => { st.files.push(newFile(st, type)); grid.draw(); };
  const rm = button('Remover', () => {
    const r = grid.selectedRow();
    if (!r) return;
    if (st.files.filter((f) => (f.type === 'LOG') === (r.type === 'LOG')).length < 2) return alertBox(r.type === 'LOG' ? 'O banco de dados precisa de ao menos um arquivo de log.' : 'O banco de dados precisa de ao menos um arquivo de dados.', 'Remover Arquivo', 'warning');
    if (!isNew && r.type !== 'LOG' && r.id === 1) return alertBox('O arquivo de dados primário não pode ser removido.', 'Remover Arquivo', 'warning');
    st.files.splice(st.files.indexOf(r), 1);
    if (!r._new) st.removedFiles.push(r);
    grid.selectedIndex = -1; grid.draw(); update();
  });
  function update() { rm.disabled = !grid.selectedRow(); }
  update();
  c.append(
    isNew ? note('O casSQL gerencia o armazenamento dos bancos internamente: ele aceita o CREATE DATABASE com estes arquivos, mas não os cria com esses nomes, tamanhos e caminhos. O estado real é conferido depois de criar.', 'warn')
      : note('O casSQL aceita ALTER DATABASE ... MODIFY/ADD/REMOVE FILE, mas pode não aplicar a alteração; o estado real é conferido depois de salvar e o que o servidor ignorou é listado.', 'warn'),
    h('div', { class: 'adb-label' }, 'Arquivos de banco de dados:'), grid,
    h('div', { class: 'adb-buttons' }, button('Adicionar', () => add('ROWS')), button('Adicionar Log', () => add('LOG')), rm));
  st.refreshFiles = () => grid.draw();
}

export function filegroupsPage(c, st, mode) {
  const isNew = mode === 'new';
  const grid = editGrid([
    { title: 'Nome', width: 160, key: 'name', kind: 'text', editable: (g) => !!g._new && g.name.toUpperCase() !== 'PRIMARY' },
    { title: 'Arquivos', width: 70, kind: 'ro', render: (g) => st.files.filter((f) => f.type !== 'LOG' && String(f.filegroup).toUpperCase() === g.name.toUpperCase()).length },
    { title: 'Somente Leitura', width: 100, key: 'readOnly', kind: 'check', editable: (g) => g.name.toUpperCase() !== 'PRIMARY' && !isNew },
    { title: 'Padrão', width: 70, kind: 'node', render: (g) => h('input', { type: 'radio', name: 'adb-fg-default', checked: !!g.default, onchange: () => { st.filegroups.forEach((x) => (x.default = x === g)); } }) },
  ], st.filegroups, { height: 200, onSelect: () => (rm.disabled = false) });
  const rm = button('Remover', () => {
    const g = grid.selectedRow();
    if (!g) return;
    if (g.name.toUpperCase() === 'PRIMARY') return alertBox('O grupo de arquivos PRIMARY não pode ser removido.', 'Remover Grupo de Arquivos', 'warning');
    if (st.files.some((f) => String(f.filegroup).toUpperCase() === g.name.toUpperCase())) return alertBox('Remova antes os arquivos deste grupo.', 'Remover Grupo de Arquivos', 'warning');
    st.filegroups.splice(st.filegroups.indexOf(g), 1);
    if (!g._new) st.removedFilegroups.push(g);
    grid.selectedIndex = -1; grid.draw(); rm.disabled = true;
  }, { disabled: true });
  const add = button('Adicionar', () => {
    let n = 1; const names = new Set(st.filegroups.map((g) => g.name.toUpperCase()));
    while (names.has(`FG${n}`)) n++;
    st.filegroups.push({ name: `FG${n}`, default: false, readOnly: false, _new: true });
    grid.draw();
  });
  c.append(h('div', { class: 'adb-label' }, 'Grupos de arquivos de dados de linhas:'), grid, h('div', { class: 'adb-buttons' }, add, rm));
  st.refreshFilegroups = () => grid.draw();
}

const CAT_ORDER = ['Automático', 'Cursor', 'Diversos', 'Recuperação', 'Estado'];
/** Página Opções. st.collation/recovery/compat/options; ctx = {collations, defaultCollation, containmentText?}. */
export function optionsPage(c, st, mode, ctx) {
  const isNew = mode === 'new';
  const coll = h('select', { class: 'inp', onchange: (e) => { st.collation = e.target.value; } });
  if (isNew) coll.append(h('option', { value: '' }, `<padrão do servidor> (${ctx.defaultCollation})`));
  for (const n of ctx.collations) coll.append(h('option', { value: n, selected: n === st.collation }, n));
  if (!isNew && !ctx.collations.includes(st.collation)) coll.append(h('option', { value: st.collation, selected: true }, st.collation));
  coll.value = st.collation;
  const rec = select(RECOVERY, st.recovery, { onchange: (e) => { st.recovery = e.target.value; } });
  const cmp = select(compatOptions(), String(st.compat), { onchange: (e) => { st.compat = Number(e.target.value); } });
  const items = S.DB_OPTIONS.filter((o) => st.options[o.key] !== undefined && (!isNew || (o.key !== 'userAccess' && o.key !== 'readOnly'))).map((o) => {
    const base = { category: o.cat, name: o.label, value: st.options[o.key], onChange: (v) => { st.options[o.key] = v; } };
    if (o.kind === 'bool') return { ...base, type: 'select', options: [['ON', 'True'], ['OFF', 'False']] };
    if (o.kind === 'enum') return { ...base, type: 'select', options: o.values };
    if (o.kind === 'number') return { ...base, type: 'number' };
    return { ...base, type: 'bool' };
  });
  items.sort((a, b) => CAT_ORDER.indexOf(a.category) - CAT_ORDER.indexOf(b.category));
  if (!isNew) items.push({ category: 'Estado', name: 'Estado do Banco de Dados', value: st.stateText });
  const cont = isNew ? select([['NONE', 'Nenhum'], ['PARTIAL', 'Parcial']], st.containment, { onchange: (e) => { st.containment = e.target.value; contNote.hidden = e.target.value === 'NONE'; } })
    : h('span', { class: 'adb-ro' }, st.containmentText || 'Nenhum');
  const contNote = note('O casSQL aceita o tipo de contenção Parcial, mas o banco continua sem contenção (containment_desc = NONE).', 'warn');
  contNote.hidden = true;
  c.append(
    frow('Ordenação:', coll), frow('Modelo de recuperação:', rec), frow('Nível de compatibilidade:', cmp), frow('Tipo de contenção:', cont), ...(isNew ? [contNote] : []),
    note('O casSQL aceita todas as opções, mas aplica só algumas (Ordenação, Modelo de recuperação, Nível de compatibilidade, Somente leitura, Restringir acesso). O estado real é conferido depois de salvar e o que o servidor ignorou é listado.', 'warn'),
    h('div', { class: 'adb-label' }, 'Outras opções:'), h('div', { class: 'adb-propgrid' }, propertyGrid(items, { description: false })));
}

export { COMPAT_LEVELS };
