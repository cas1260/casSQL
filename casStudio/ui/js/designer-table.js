// Designer de Tabela (documento): grade de colunas + painel "Propriedades da Coluna". Salvar = diff → ALTERs.
import { studio } from './studio.js';
import { h, icon, toolbar, splitter, contextMenu, showDialog, promptBox, confirmBox, alertBox, showError, toast, propertyGrid, clear, input, field, select } from './ui.js';
import { qs } from './sql.js';
import {
  modelFromMeta, newModel, blankColumn, diffTable, validateModel, setPrimaryKey, renameColumnRefs, dropColumnRefs, changeScript, executableBatch,
  clone, TYPES, typeParts, changeBaseType, buildType, canIdentity, loadReferencing, pkColumns,
} from './designer-diff.js';
import { loadTable, dbCollation } from './scripting-meta.js';
import { relationsDialog, indexesDialog, checksDialog, tablePropsDialog } from './designer-dlg.js';

const SYSTEM_TYPES = TYPES.map((t) => t.replace(/\(.*$/, ''));
const BASE_LIST = [...new Set(SYSTEM_TYPES)];

export async function tableDesigner(server, db, obj) {
  let model, orig = null, udts = [];
  try {
    udts = (await studio.query(server, `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.types WHERE is_user_defined = 1 AND is_table_type = 0 ORDER BY 1, 2`, { db })).map((r) => `${r.s}.${r.name}`);
    if (obj) {
      const meta = await loadTable(server, db, obj.schema || 'dbo', obj.name);
      const ref = await loadReferencing(server, db, meta.schema, meta.name);
      orig = modelFromMeta(meta, ref);
      model = clone(orig); // mesmos ids de coluna: o diff casa as colunas por id
    } else {
      const names = new Set((await studio.query(server, `SELECT name FROM sys.tables WHERE SCHEMA_NAME(schema_id) = N'dbo'`, { db })).map((r) => r.name.toLowerCase()));
      let i = 1; while (names.has(`tabela_${i}`)) i++;
      model = newModel('dbo', `Tabela_${i}`, await dbCollation(server, db));
    }
  } catch (e) { return showError(e, 'Designer de Tabela'); }

  const title = () => `${model.schema}.${model.name} - ${server.name || server.host || ''}.${db}`;
  let doc, dirty = false, selRow = 0;
  const setDirty = (b) => { dirty = b; doc?.setDirty?.(b); };

  const gridBody = h('tbody');
  const gridTable = h('table', { class: 'dsg-grid' },
    h('thead', null, h('tr', null, h('th', { class: 'sel' }), h('th', null, 'Nome da Coluna'), h('th', null, 'Tipo de Dados'), h('th', { style: 'width:110px' }, 'Permitir Nulos'))), gridBody);
  const gridWrap = h('div', { class: 'dsg-grid-wrap' }, gridTable);
  const propsHost = h('div', { class: 'dsg-colprops' });
  const warn = h('div', { class: 'dsg-warn', hidden: true });

  const named = () => model.columns.filter((c) => c.name.trim() || c.origName);
  const current = () => model.columns[selRow] || null;

  function ensureBlank() {
    const last = model.columns[model.columns.length - 1];
    if (!last || last.name.trim() || last.origName) model.columns.push(blankColumn({ type: 'int', nullable: true }));
  }

  function renderGrid(focusCell) {
    ensureBlank();
    clear(gridBody);
    const pk = new Set(pkColumns(model));
    model.columns.forEach((c, i) => {
      const isBlank = !c.name.trim() && !c.origName;
      const nameIn = h('input', { class: 'dsg-cell', value: c.name, spellcheck: false, 'data-r': i, 'data-c': 0,
        oninput: () => { const was = c.name; c.name = nameIn.value; if (was && was !== c.name) renameColumnRefs(model, was, c.name); setDirty(true); },
        onchange: () => { if (isBlank && c.name.trim()) { renderGrid({ r: i, c: 1 }); } else renderProps(); },
        onfocus: () => selectRow(i, true) });
      const typeIn = h('input', { class: 'dsg-cell', value: c.computed ? '' : c.type, list: 'dsg-types', spellcheck: false, 'data-r': i, 'data-c': 1, disabled: !!c.computed, placeholder: c.computed ? '(computada)' : '',
        onchange: () => { const t = typeIn.value.trim(); c.type = t.includes('(') || !BASE_LIST.includes(t.toLowerCase()) ? t.replace(/^\[|\]$/g, '') : changeBaseType(c.type, t); c.udt = c.type.includes('.') || (!BASE_LIST.includes(c.type.replace(/\(.*$/, '').toLowerCase())); if (c.udt) { c.typeSchema = c.type.includes('.') ? c.type.split('.')[0] : 'dbo'; } else c.typeSchema = null; if (!canIdentity(c.type) && !c.udt) c.identity = null; setDirty(true); typeIn.value = c.type; renderProps(); },
        onfocus: () => selectRow(i, true) });
      const nullIn = h('input', { type: 'checkbox', checked: !!c.nullable, disabled: isBlank || !!c.identity || pk.has(c.name), 'data-r': i, 'data-c': 2,
        onchange: () => { c.nullable = nullIn.checked; setDirty(true); renderProps(); }, onfocus: () => selectRow(i, true) });
      for (const el of [nameIn, typeIn]) el.addEventListener('focus', () => el.select());
      const sel = h('td', { class: 'sel' }, pk.has(c.name) && c.name ? icon('key') : (i === selRow ? h('span', { class: 'arrow' }, '▶') : null));
      const tr = h('tr', { class: i === selRow ? 'cur' : '', oncontextmenu: (e) => { selectRow(i, false); rowMenu(e, i); } },
        h('td', { class: 'sel', onclick: () => selectRow(i, false), oncontextmenu: (e) => { selectRow(i, false); rowMenu(e, i); } }, sel.firstChild || ''),
        h('td', null, nameIn), h('td', null, typeIn), h('td', { class: 'chk' }, nullIn));
      tr.addEventListener('mousedown', () => { if (i !== selRow) selectRow(i, true); });
      gridBody.append(tr);
    });
    if (focusCell) gridBody.querySelector(`[data-r="${focusCell.r}"][data-c="${focusCell.c}"]`)?.focus();
    renderProps();
  }

  function selectRow(i, keepFocus) {
    if (i === selRow) return;
    selRow = i;
    [...gridBody.children].forEach((tr, j) => tr.classList.toggle('cur', j === i));
    [...gridBody.children].forEach((tr, j) => { const s = tr.cells[0]; if (!s.querySelector('.ic')) s.textContent = j === i ? '▶' : ''; });
    renderProps();
    void keepFocus;
  }

  function rowMenu(e, i) {
    const c = model.columns[i];
    const real = c && (c.name.trim() || c.origName);
    const isPk = pkColumns(model).includes(c?.name);
    contextMenu(e, [
      { text: isPk ? 'Remover Chave Primária' : 'Definir Chave Primária', icon: 'key', disabled: !real, onClick: () => togglePk(i) },
      { text: 'Inserir Coluna', icon: 'add', onClick: () => { model.columns.splice(i, 0, blankColumn()); setDirty(true); renderGrid({ r: i, c: 0 }); } },
      { text: 'Excluir Coluna', icon: 'delete', disabled: !real, onClick: () => deleteColumn(i) },
      '-',
      { text: 'Relações...', icon: 'fkey', onClick: () => openRelations() },
      { text: 'Índices/Chaves...', icon: 'index', onClick: () => openIndexes() },
      { text: 'Restrições de Verificação...', icon: 'constraint', onClick: () => openChecks() },
      '-',
      { text: 'Propriedades', icon: 'properties', onClick: () => openTableProps() },
    ]);
  }

  function togglePk(i) {
    const c = model.columns[i];
    if (!c || !c.name.trim()) return;
    // seleciona a linha atual; com Ctrl, várias linhas seria o SSMS — aqui alterna a coluna atual na PK
    const cur = pkColumns(model);
    const next = cur.includes(c.name) ? cur.filter((n) => n !== c.name) : [...cur, c.name];
    setPrimaryKey(model, next);
    setDirty(true); renderGrid();
  }

  function deleteColumn(i) {
    const c = model.columns[i];
    if (!c) return;
    const notes = c.name ? dropColumnRefs(model, c.name) : [];
    model.columns.splice(i, 1);
    if (selRow >= model.columns.length) selRow = Math.max(0, model.columns.length - 1);
    setDirty(true); renderGrid();
    if (notes.length) toast(notes.join(' '), 'warning', 6000);
  }

  // ---- painel Propriedades da Coluna -------------------------------------------------------
  function renderProps() {
    clear(propsHost);
    const c = current();
    if (!c || (!c.name.trim() && !c.origName)) { propsHost.append(h('div', { class: 'hint', style: 'padding:8px' }, 'Digite o nome da coluna na grade para definir suas propriedades.')); return; }
    const t = typeParts(c.type);
    const set = (fn, redraw = true) => (v) => { fn(v); setDirty(true); if (redraw) renderGrid(); };
    const udtOpt = udts.map((u) => [u, u]);
    const items = [
      { category: '(Geral)', name: '(Nome)', value: c.name, readonly: false, type: 'text', onChange: (v) => { const was = c.name; c.name = v.trim(); renameColumnRefs(model, was, c.name); setDirty(true); renderGrid(); } },
      { category: '(Geral)', name: 'Padrão ou Associação', value: c.default?.definition ?? '', readonly: false, type: 'text', description: 'Valor padrão (ex.: 0, (getdate()), N\'x\').', onChange: (v) => { const x = v.trim(); c.default = x ? { name: c.default?.name || `DF_${model.name}_${c.name}`, definition: x } : null; setDirty(true); } },
      { category: '(Geral)', name: 'Permitir Nulos', value: c.nullable, readonly: false, type: 'bool', onChange: set((v) => { c.nullable = v; }) },
      { category: '(Geral)', name: 'Tipo de Dados', value: c.udt ? c.type : t.base, readonly: false, type: 'select', options: [...BASE_LIST, ...udtOpt.map((u) => u[0])], onChange: set((v) => { c.type = changeBaseType(c.type, v); c.udt = !BASE_LIST.includes(v.toLowerCase()); c.typeSchema = c.udt ? (v.includes('.') ? v.split('.')[0] : 'dbo') : null; if (!c.udt && !canIdentity(c.type)) c.identity = null; }) },
    ];
    if (!c.udt && ['char', 'varchar', 'nchar', 'nvarchar', 'binary', 'varbinary'].includes(t.base)) {
      items.push({ category: '(Geral)', name: 'Comprimento', value: t.length ?? '', readonly: false, type: 'text', description: 'Número de caracteres/bytes ou "max".', onChange: set((v) => { c.type = buildType({ base: t.base, length: String(v).toLowerCase() }); }) });
    }
    if (['decimal', 'numeric'].includes(t.base)) {
      items.push({ category: '(Geral)', name: 'Precisão', value: t.precision ?? '', readonly: false, type: 'number', onChange: set((v) => { c.type = buildType({ base: t.base, precision: v, scale: t.scale }); }) });
      items.push({ category: '(Geral)', name: 'Escala', value: t.scale ?? '', readonly: false, type: 'number', onChange: set((v) => { c.type = buildType({ base: t.base, precision: t.precision, scale: v }); }) });
    }
    if (['datetime2', 'time', 'datetimeoffset'].includes(t.base)) {
      items.push({ category: '(Geral)', name: 'Escala', value: t.scale ?? '', readonly: false, type: 'number', onChange: set((v) => { c.type = buildType({ base: t.base, scale: v }); }) });
    }
    const canId = !c.udt && canIdentity(c.type) && !c.computed;
    items.push(
      { category: 'Designer de Tabela', name: 'É Identidade', value: !!c.identity, readonly: !canId, type: 'bool', onChange: canId ? set((v) => { c.identity = v ? { seed: 1, inc: 1 } : null; if (v) { c.nullable = false; c.default = null; } }) : undefined },
      { category: 'Designer de Tabela', name: 'Semente de Identidade', value: c.identity?.seed ?? '', readonly: !c.identity, type: 'number', onChange: c.identity ? set((v) => { c.identity.seed = Number(v) || 1; }, false) : undefined },
      { category: 'Designer de Tabela', name: 'Incremento de Identidade', value: c.identity?.inc ?? '', readonly: !c.identity, type: 'number', onChange: c.identity ? set((v) => { c.identity.inc = Number(v) || 1; }, false) : undefined },
      { category: 'Designer de Tabela', name: 'Fórmula (coluna computada)', value: c.computed?.definition ?? '', readonly: false, type: 'text', description: 'Deixe em branco para uma coluna normal.', onChange: set((v) => { const x = v.trim(); c.computed = x ? { definition: x, persisted: !!c.computed?.persisted } : null; if (x) { c.identity = null; c.default = null; } }) },
      { category: 'Designer de Tabela', name: 'É Persistida', value: !!c.computed?.persisted, readonly: !c.computed, type: 'bool', onChange: c.computed ? set((v) => { c.computed.persisted = v; }, false) : undefined },
      { category: 'Designer de Tabela', name: 'Collation', value: c.collation ?? '', readonly: !['string'].includes(typeFamilyOf(c)), type: 'text', description: 'Em branco = collation do banco de dados.', onChange: ['string'].includes(typeFamilyOf(c)) ? set((v) => { c.collation = v.trim() || null; }, false) : undefined },
      { category: 'Designer de Tabela', name: 'Descrição', value: c.description ?? '', readonly: false, type: 'text', description: 'Gravada como propriedade estendida MS_Description.', onChange: set((v) => { c.description = v; }, false) },
    );
    propsHost.append(h('div', { class: 'dsg-colprops-title' }, 'Propriedades da Coluna'), propertyGrid(items.map((i) => (i.onChange ? i : { ...i, onChange: undefined }))));
  }
  const typeFamilyOf = (c) => (/char|text/i.test(c.type) && !c.udt ? 'string' : 'other');

  // ---- diálogos -----------------------------------------------------------------------------
  const guardNew = () => { if (!named().length) { alertBox('Adicione ao menos uma coluna primeiro.', 'cas Management Studio', 'warning'); return false; } return true; };
  async function openRelations() { if (guardNew() && await relationsDialog(server, db, model)) { setDirty(true); updateWarn(); } }
  async function openIndexes() { if (guardNew() && await indexesDialog(model)) { setDirty(true); renderGrid(); } }
  async function openChecks() { if (guardNew() && await checksDialog(model)) { setDirty(true); updateWarn(); } }
  async function openTableProps() { if (await tablePropsDialog(server, db, model)) { setDirty(true); doc?.setTitle?.(title()); } }

  // ---- salvar -------------------------------------------------------------------------------
  const plan = () => diffTable(orig, model);
  function updateWarn() {
    if (!orig) { warn.hidden = true; return; }
    let r;
    try { r = plan(); } catch (e) { warn.hidden = false; warn.textContent = e.message; return; }
    warn.hidden = !r.rebuild;
    warn.textContent = r.rebuild ? 'Salvar alterações requer recriar a tabela: ' + r.reasons.join(' ') : '';
  }

  /** Plano para Salvar/Gerar Script: a recusa do diff vira aviso, como os erros de validação. */
  async function checkedPlan() {
    try { return plan(); } catch (e) { await alertBox(e.message, 'Designer de Tabela', 'warning'); return null; }
  }

  async function chooseName() {
    const nm = await promptBox('Digite um nome para a tabela:', model.name, 'Escolher Nome');
    if (nm == null) return false;
    if (!nm.trim()) { alertBox('Informe o nome da tabela.', 'cas Management Studio', 'warning'); return chooseName(); }
    const old = model.name;
    model.name = nm.trim();
    // nomes gerados automaticamente acompanham o nome escolhido (PK_Tabela_1 → PK_Produto)
    for (const i of model.indexes) if (i.name.startsWith(`PK_${old}`) || i.name.startsWith(`IX_${old}`)) i.name = i.name.replace(old, model.name);
    for (const c of model.columns) if (c.default?.name === `DF_${old}_${c.name}`) c.default.name = `DF_${model.name}_${c.name}`;
    for (const f of model.foreignKeys) if (f.name.startsWith(`FK_${old}_`)) f.name = f.name.replace(old, model.name);
    for (const k of model.checks) if (k.name.startsWith(`CK_${old}_`)) k.name = k.name.replace(old, model.name);
    doc?.setTitle?.(title());
    return true;
  }

  async function save() {
    if (!dirty && orig) { toast('Não há alterações a salvar.', 'info'); return true; }
    if (!orig && !(await chooseName())) return false;
    const errs = validateModel(model);
    if (errs.length) { await alertBox(errs.join('\n'), 'Designer de Tabela', 'warning'); return false; }
    const r = await checkedPlan();
    if (!r) return false;
    if (!r.statements.length) { setDirty(false); toast('Não há alterações a salvar.', 'info'); return true; }
    if (r.rebuild) {
      const a = await confirmBox('Salvar alterações requer recriar a tabela. Os dados serão copiados para uma tabela nova e a tabela original será excluída. Isso pode causar perda de dados se a alteração não for compatível.\n\nMotivo(s): ' + r.reasons.join(' ') + '\n\nDeseja continuar?', 'Avisos do Designer de Tabela', ['Sim', 'Cancelar']);
      if (a !== 'Sim') return false;
    }
    try {
      studio.status('Salvando tabela...', 'busy');
      await studio.exec(server, executableBatch(r.statements), { db });
    } catch (e) { studio.status('Erro ao salvar a tabela', 'error'); await showError(e, 'Salvar'); return false; }
    studio.status('Tabela salva.', 'ok');
    studio.emit('objects-changed', { server, db, folder: 'tables' });
    const wasNew = !orig;
    try {
      const meta = await loadTable(server, db, model.schema, model.name);
      const ref = await loadReferencing(server, db, meta.schema, meta.name);
      orig = modelFromMeta(meta, ref); model = clone(orig); selRow = Math.min(selRow, model.columns.length);
    } catch (e) { showError(e); }
    setDirty(false); doc?.setTitle?.(title()); renderGrid(); updateWarn();
    toast(wasNew ? `Tabela ${model.schema}.${model.name} criada.` : 'Alterações salvas.', 'ok');
    return true;
  }

  async function scriptChanges() {
    const errs = validateModel(model);
    if (errs.length) { await alertBox(errs.join('\n'), 'Designer de Tabela', 'warning'); return; }
    const r = await checkedPlan();
    if (!r) return;
    const text = changeScript(r.statements, r);
    const dlg = showDialog({
      title: 'Gerar Script de Alteração', icon: 'script', width: 760, height: 480,
      content: (body) => {
        body.append(h('textarea', { class: 'inp dsg-script', readOnly: true, value: text, spellcheck: false }));
      },
      buttons: [
        { text: 'Abrir em Nova Consulta', primary: true, onClick: async () => { await studio.openQuery({ server, db, text: `USE ${'[' + db.replace(/]/g, ']]') + ']'}\nGO\n` + text }); return true; } },
        { text: 'Salvar em Arquivo...', onClick: async () => { const p = await studio.saveFileDialog({ title: 'Salvar Script de Alteração', defaultName: `${model.name}_alteracao.sql`, filters: [['Arquivos SQL', '.sql']] }); if (p) { await studio.writeFile(p, text); toast('Script salvo.', 'ok'); } return false; } },
        { text: 'Fechar', cancel: true },
      ],
    });
    await dlg.result;
  }

  async function discard() {
    if (!dirty) return;
    const r = await confirmBox('Descartar as alterações e recarregar a tabela do servidor?', 'cas Management Studio', ['Sim', 'Não']);
    if (r !== 'Sim') return;
    if (orig) { const meta = await loadTable(server, db, orig.origSchema, orig.origName); const ref = await loadReferencing(server, db, meta.schema, meta.name); orig = modelFromMeta(meta, ref); model = clone(orig); }
    else { model = newModel(model.schema, model.name, model.dbCollation); }
    selRow = 0; setDirty(false); renderGrid(); updateWarn();
  }

  // ---- documento ----------------------------------------------------------------------------
  const tb = toolbar([
    { icon: 'save', title: 'Salvar (Ctrl+S)', onClick: () => save() },
    { icon: 'script', text: 'Gerar Script de Alteração', title: 'Mostra o script sem aplicar', onClick: () => scriptChanges() },
    '-',
    { icon: 'key', title: 'Definir Chave Primária', onClick: () => togglePk(selRow) },
    { icon: 'add', title: 'Inserir Coluna', onClick: () => { model.columns.splice(selRow, 0, blankColumn()); setDirty(true); renderGrid({ r: selRow, c: 0 }); } },
    { icon: 'delete', title: 'Excluir Coluna', onClick: () => deleteColumn(selRow) },
    '-',
    { icon: 'fkey', title: 'Relações...', onClick: openRelations },
    { icon: 'index', title: 'Índices/Chaves...', onClick: openIndexes },
    { icon: 'constraint', title: 'Restrições de Verificação...', onClick: openChecks },
    { icon: 'properties', title: 'Propriedades', onClick: openTableProps },
    '-',
    { icon: 'refresh', title: 'Descartar alterações', onClick: () => discard() },
  ]);
  const root = h('div', { class: 'dsg-doc dsg-tbl' }, tb, warn, splitter(gridWrap, propsHost, { ratio: 0.55, key: 'dsg-tbl' }),
    h('datalist', { id: 'dsg-types' }, [...TYPES.map((t) => t.replace(/\(.*$/, '')), ...udts].filter((v, i, a) => a.indexOf(v) === i).map((t) => h('option', { value: t }))));
  root.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') { e.preventDefault(); save(); }
    if ((e.key === 'Delete') && e.target.classList?.contains('sel')) deleteColumn(selRow);
  });
  gridBody.addEventListener('keydown', (e) => {
    const t = e.target; if (!t.dataset?.r) return;
    const r = Number(t.dataset.r), c = Number(t.dataset.c);
    const go = (rr, cc) => { e.preventDefault(); gridBody.querySelector(`[data-r="${rr}"][data-c="${cc}"]`)?.focus(); };
    if (e.key === 'ArrowDown' && r < model.columns.length - 1) go(r + 1, c);
    else if (e.key === 'ArrowUp' && r > 0) go(r - 1, c);
    else if (e.key === 'Enter' && t.tagName === 'INPUT' && t.type !== 'checkbox') { t.dispatchEvent(new Event('change')); setTimeout(() => go(Math.min(r + 1, model.columns.length - 1), c), 0); }
  });

  doc = await studio.openDocument({
    id: `table-designer:${server.id || server.name}:${db}:${orig ? `${orig.schema}.${orig.name}` : `novo-${Date.now()}`}`,
    title: title(), icon: 'table',
    render: (container, d) => { doc = d; container.append(root); renderGrid(); updateWarn(); },
    onClose: async () => {
      if (!dirty) return true;
      const r = await confirmBox(`Salvar as alterações em ${model.schema}.${model.name}?`, 'cas Management Studio', ['Sim', 'Não', 'Cancelar']);
      if (r === 'Sim') return (await save()) ? true : false;
      return r === 'Não' ? true : false;
    },
  });
  return doc;
}

export { qs, input, field, select };
