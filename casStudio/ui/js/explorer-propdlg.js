// Diálogo "Propriedades" do Pesquisador de Objetos (tabela, coluna, índice, sequência, exibição, rotinas...).
// Tipos administrados por outros módulos (banco, logon, usuário, trabalho...) são delegados a eles.
import { h, showDialog, propertyGrid, simpleTable, field, input, select, checkbox, numberInput, toast, errText, clear, icon, confirmBox } from './ui.js';
import { studio } from './studio.js';
import { qn, q2, qs } from './sql.js';
import * as M from './explorer-meta.js';
import * as S from './explorer-sql.js';
import { nodeProperties } from './explorer-props.js';

const DELEGATE = {
  server: ['./admin/server.js', 'serverProperties', (s) => [s.server]],
  database: ['./admin/database.js', 'databaseProperties', (s) => [s.server, s.name]],
  login: ['./admin/security.js', 'loginProperties', (s) => [s.server, s.name]],
  'server-role': ['./admin/security.js', 'serverRoleProperties', (s) => [s.server, s.name]],
  credential: ['./admin/security.js', 'credentialProperties', (s) => [s.server, s.name]],
  user: ['./admin/security.js', 'userProperties', (s) => [s.server, s.db, s.name]],
  role: ['./admin/security.js', 'databaseRoleProperties', (s) => [s.server, s.db, s.name]],
  schema: ['./admin/security.js', 'schemaProperties', (s) => [s.server, s.db, s.name]],
  'backup-device': ['./admin/database.js', 'backupDeviceProperties', (s) => [s.server, s.name]],
  job: ['./admin/agent.js', 'jobProperties', (s) => [s.server, s.name]],
  operator: ['./admin/agent.js', 'operatorProperties', (s) => [s.server, s.name]],
  alert: ['./admin/agent.js', 'alertProperties', (s) => [s.server, s.name]],
  agent: ['./admin/agent.js', 'agentProperties', (s) => [s.server]],
  diagram: ['./diagram.js', 'openDiagram', (s) => [s.server, s.db, s.name]],
};
const PERMISSIONS = new Set(['table', 'view', 'procedure', 'function', 'sequence', 'synonym', 'type']);

export async function openProperties(sel) {
  const d = DELEGATE[sel.kind];
  if (d) return studio.invoke(d[0], d[1], ...d[2](sel));
  if (sel.kind === 'folder' || sel.kind === 'info' || sel.kind === 'error') { toast('Este item não tem propriedades.', 'info'); return; }
  const pages = [{ title: 'Geral', icon: 'properties', render: async (c) => { c.append(propertyGrid(await nodeProperties(sel))); } }];
  if (sel.kind === 'column') pages.push({ title: 'Coluna', icon: 'column', render: (c, dlg) => columnPage(c, dlg, sel) });
  if (sel.kind === 'sequence') pages.push({ title: 'Valores', icon: 'sequence', render: (c, dlg) => sequencePage(c, dlg, sel) });
  if (sel.kind === 'index') pages.push({ title: 'Colunas', icon: 'index', render: (c) => indexColumnsPage(c, sel) }, { title: 'Fragmentação', icon: 'stats', render: (c) => fragPage(c, sel) });
  if (PERMISSIONS.has(sel.kind)) pages.push({ title: 'Permissões', icon: 'security', render: (c) => permPage(c, sel) });
  if (S.extPropSupported(sel.kind)) pages.push({ title: 'Propriedades Estendidas', icon: 'info', render: (c, dlg) => extPage(c, dlg, sel) });
  const pending = async (dlg) => { const all = []; for (const c of [...(dlg.changes || [])].sort((a, b) => a.order - b.order)) all.push(...(await c.fn())); return all; };
  const label = S.KIND_LABEL[sel.kind];
  return showDialog({
    title: `Propriedades${label ? ' de ' + label : ''} - ${sel.schema && !sel.parentName ? sel.schema + '.' : ''}${sel.name}`,
    icon: 'properties', width: 760, height: 520, pages, server: sel.server, db: sel.db,
    script: async (dlg) => { const s = await pending(dlg); if (!s.length) throw new Error('Nenhuma alteração para gerar script.'); return `USE ${qn(sel.db)};\nGO\n` + s.join(';\nGO\n') + ';\n'; },
    buttons: [{ text: 'OK', primary: true, onClick: async (dlg) => {
      dlg.setBusy(true);
      try {
        const stmts = await pending(dlg);
        for (const s of stmts) await studio.exec(sel.server, s, { db: sel.db });
        if (stmts.length) studio.emit('objects-changed', { server: sel.server, db: sel.db, folder: FOLDER_OF[sel.kind] });
      } finally { dlg.setBusy(false); }
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
}

const FOLDER_OF = { table: 'tables', view: 'views', column: 'tables', index: 'tables', procedure: 'procedures', function: 'functions', sequence: 'sequences', synonym: 'synonyms', type: 'types' };
/** Cada página registra uma função que devolve as instruções T-SQL pendentes (aplicadas em OK ou mostradas em Script). */
/** order: instruções que citam o nome atual (propriedades estendidas) rodam antes das que renomeiam (order 2). */
function register(dlg, fn, order = 1) { (dlg.changes ||= []).push({ fn, order }); }
// ---------------------------------------------------------------------------------------------
async function extPage(c, dlg, sel) {
  const base = await studio.query(sel.server, S.extPropsSql(sel), { db: sel.db });
  const before = base.map((r) => ({ name: r.name, value: r.value ?? '' }));
  const rows = before.map((r) => ({ ...r }));
  const body = h('tbody');
  const draw = () => {
    clear(body);
    rows.forEach((r, i) => body.append(h('tr', null,
      h('td', null, h('input', { class: 'inp', value: r.name, style: 'width:100%', oninput: (e) => { r.name = e.target.value; } })),
      h('td', null, h('input', { class: 'inp', value: r.value, style: 'width:100%', oninput: (e) => { r.value = e.target.value; } })),
      h('td', null, h('button', { class: 'btn', title: 'Remover', onclick: () => { rows.splice(i, 1); draw(); } }, icon('delete'))))));
  };
  draw();
  c.append(h('div', { class: 'oe-pg' }, h('div', { class: 'stable-wrap', style: 'height:280px' }, h('table', { class: 'stable' },
    h('thead', null, h('tr', null, h('th', null, 'Nome'), h('th', null, 'Valor'), h('th', { style: 'width:36px' }))), body)),
  h('button', { class: 'btn', onclick: () => { rows.push({ name: '', value: '' }); draw(); } }, icon('add'), ' Adicionar propriedade')));
  register(dlg, async () => S.extPropsDiff(sel, before, rows));
}

// ---------------------------------------------------------------------------------------------
const TYPE_RE = /^(?:[A-Za-z_][\w]*\.)?[A-Za-z_][\w]*(?:\s*\(\s*(?:max|\d+)(?:\s*,\s*\d+)?\s*\))?$/i;
export const sqlColumnDetail = (schema, table, col) => 'SELECT c.name, ty.name AS type_name, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.is_computed, c.collation_name, ty.is_user_defined, '
  + '(SELECT collation_name FROM sys.databases WHERE name = DB_NAME()) AS db_collation, '
  + '(SELECT TOP 1 d.definition FROM sys.default_constraints d WHERE d.parent_object_id = c.object_id AND d.parent_column_id = c.column_id) AS default_definition, '
  + '(SELECT TOP 1 d.name FROM sys.default_constraints d WHERE d.parent_object_id = c.object_id AND d.parent_column_id = c.column_id) AS default_name '
  + `FROM sys.columns c JOIN sys.types ty ON ty.user_type_id = c.user_type_id WHERE c.object_id = ${M.oid(schema, table)} AND c.name = ${qs(col)}`;

/** Instruções para aplicar a edição da coluna (renomear, tipo/nulo). Lança Error se inválido. */
export function columnEditSql(sel, orig, cur) {
  const out = [];
  const t = String(cur.type ?? '').trim();
  if (t !== orig.type || cur.nullable !== orig.nullable) {
    if (!TYPE_RE.test(t)) throw new Error('Tipo de dados inválido. Use, por exemplo: int, nvarchar(100), decimal(18,2), varchar(max).');
    // sem COLLATE a coluna volta à collation do banco
    const collate = orig.collation && orig.collation !== orig.dbCollation && /^(n?(var)?char|n?text)\b/i.test(t) ? ` COLLATE ${orig.collation}` : '';
    out.push(`ALTER TABLE ${q2(sel.schema, sel.parentName)} ALTER COLUMN ${qn(sel.name)} ${t}${collate}${cur.nullable ? ' NULL' : ' NOT NULL'}`);
  }
  const nn = String(cur.name ?? '').trim();
  if (nn !== sel.name) out.push(S.renameSql(sel, nn));
  return out;
}

async function columnPage(c, dlg, sel) {
  const r = (await studio.query(sel.server, sqlColumnDetail(sel.schema, sel.parentName, sel.name), { db: sel.db }))[0];
  if (!r) { c.append(h('div', { class: 'oe-hint' }, 'A coluna não existe mais. Atualize o Pesquisador de Objetos.')); return; }
  const orig = { type: M.columnType(r), nullable: M.isTrue(r.is_nullable), collation: r.collation_name, dbCollation: r.db_collation };
  const readOnly = M.isTrue(r.is_identity) || M.isTrue(r.is_computed);
  const name = input(sel.name, { style: 'width:100%' });
  const type = input(orig.type, { style: 'width:100%', disabled: readOnly });
  const nul = checkbox('Permitir nulos', orig.nullable, { disabled: readOnly });
  c.append(h('div', { class: 'form oe-pg' }, field('Nome da coluna', name), field('Tipo de dados', type), nul,
    field('Identidade', input(M.isTrue(r.is_identity) ? 'Sim' : 'Não', { disabled: true })),
    field('Coluna computada', input(M.isTrue(r.is_computed) ? 'Sim' : 'Não', { disabled: true })),
    field('Valor padrão', input(r.default_definition ? `${r.default_definition} (${r.default_name})` : '', { disabled: true })),
    field('Agrupamento', input(r.collation_name || '', { disabled: true })),
    readOnly ? h('div', { class: 'oe-hint' }, 'Colunas de identidade ou computadas só podem ser renomeadas aqui; para alterar o restante use o Designer de Tabelas.') : null));
  register(dlg, async () => columnEditSql(sel, orig, { name: name.value, type: type.value, nullable: nul.checked }), 2);
}

// ---------------------------------------------------------------------------------------------
async function sequencePage(c, dlg, sel) {
  const r = (await studio.query(sel.server, `SELECT start_value, increment, minimum_value, maximum_value, is_cycling, is_cached, cache_size, current_value FROM sys.sequences WHERE object_id = ${M.oid(sel.schema, sel.name)}`, { db: sel.db }))[0];
  if (!r) { c.append(h('div', { class: 'oe-hint' }, 'A sequência não existe mais.')); return; }
  const dflt = (v, lo) => (String(v) === (lo ? '-9223372036854775808' : '9223372036854775807') ? '' : String(v ?? ''));
  const v = { increment: numberInput(r.increment), min: input(dflt(r.minimum_value, true), { placeholder: 'sem mínimo' }), max: input(dflt(r.maximum_value, false), { placeholder: 'sem máximo' }),
    cache: input(M.isTrue(r.is_cached) ? String(r.cache_size ?? '') : '', { placeholder: 'sem cache' }), start: input(String(r.current_value ?? r.start_value ?? ''), { disabled: true }) };
  const cyc = checkbox('Ciclo', M.isTrue(r.is_cycling));
  const restart = checkbox('Reiniciar a sequência em', false);
  restart.input.onchange = () => { v.start.disabled = !restart.checked; };
  c.append(h('div', { class: 'form oe-pg' }, field('Valor atual', input(String(r.current_value ?? ''), { disabled: true })), field('Incremento', v.increment),
    field('Valor mínimo', v.min), field('Valor máximo', v.max), cyc, field('Tamanho do cache', v.cache), h('div', { class: 'oe-frow' }, restart, v.start)));
  register(dlg, async () => [S.alterSequenceSql(sel.schema, sel.name, { restart: restart.checked, start: v.start.value, increment: v.increment.value, min: v.min.value, max: v.max.value, cycle: cyc.checked, cache: v.cache.value })]);
}

// ---------------------------------------------------------------------------------------------
async function indexColumnsPage(c, sel) {
  const rows = await studio.query(sel.server, M.sqlIndexColumns(sel.schema, sel.parentName, sel.name), { db: sel.db });
  c.append(h('div', { class: 'oe-pg' }, simpleTable([
    { title: 'Coluna', render: (r) => r.name }, { title: 'Fun\u00e7\u00e3o', width: 110, render: (r) => (M.isTrue(r.is_included_column) ? 'Incluída' : 'Chave') },
    { title: 'Ordem', width: 110, render: (r) => (M.isTrue(r.is_included_column) ? '' : M.isTrue(r.is_descending_key) ? 'Decrescente' : 'Crescente') }], rows, { height: 280 })));
}

async function fragPage(c, sel) {
  let rows = [];
  let err = null;
  try {
    rows = await studio.query(sel.server, `SELECT avg_fragmentation_in_percent, page_count, avg_page_space_used_in_percent, record_count FROM sys.dm_db_index_physical_stats(DB_ID(), ${M.oid(sel.schema, sel.parentName)}, `
      + `(SELECT index_id FROM sys.indexes WHERE object_id = ${M.oid(sel.schema, sel.parentName)} AND name = ${qs(sel.name)}), NULL, 'LIMITED')`, { db: sel.db });
  } catch (e) { err = errText(e); }
  if (err) c.append(h('div', { class: 'oe-hint' }, 'Não foi possível consultar a fragmentação: ' + err));
  else if (!rows.length) c.append(h('div', { class: 'oe-hint' }, 'O casSQL não devolve estatísticas físicas de fragmentação (sys.dm_db_index_physical_stats vazio) para este índice.'));
  else c.append(h('div', { class: 'oe-pg' }, simpleTable([
    { title: 'Fragmentação (%)', render: (r) => r.avg_fragmentation_in_percent }, { title: 'Páginas', render: (r) => r.page_count },
    { title: 'Densidade da página (%)', render: (r) => r.avg_page_space_used_in_percent }, { title: 'Registros', render: (r) => r.record_count }], rows)));
}

async function permPage(c, sel) {
  c.append(h('div', { class: 'form oe-pg' }, h('div', { class: 'oe-hint' }, 'As permissões do objeto são administradas na janela de permissões (usuários ou funções, GRANT/DENY/REVOKE).'),
    h('button', { class: 'btn', onclick: () => studio.invoke('./admin/security.js', 'objectPermissions', sel.server, sel.db, { schema: sel.schema, name: sel.name, type: S.SCRIPT_TYPE[sel.kind]?.[0], objectType: sel.objectType }) }, icon('security'), ' Abrir Permissões...')));
}

export { confirmBox, select };


