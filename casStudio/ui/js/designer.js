// Designers (contrato README): tableDesigner(server, db, obj|null) · viewDesigner(server, db, obj|null) ·
// queryDesigner(server, db, sql) → Promise<string|null>. Implementações em designer-table.js / designer-query.js.
import { studio } from './studio.js';
import { h, showDialog, confirmBox, alertBox, showError, promptBox, toast } from './ui.js';
import { q2, qn } from './sql.js';
import { replaceLeadingCreate } from './sql.js';

export async function tableDesigner(server, db, obj = null) {
  return (await import('./designer-table.js')).tableDesigner(server, db, obj);
}

/** Design Query in Editor (Ctrl+Shift+Q): diálogo modal; OK devolve o SQL, Cancelar devolve null. */
export async function queryDesigner(server, db, sql = '') {
  const { mountQueryBuilder } = await import('./designer-query.js');
  const host = h('div', { style: 'flex:1;display:flex;flex-direction:column;min-height:0' });
  let qb;
  const dlg = showDialog({
    title: 'Designer de Consultas', icon: 'query', width: 980, height: 660, content: host,
    buttons: [{ text: 'OK', primary: true, onClick: () => qb.getSql() }, { text: 'Cancelar', cancel: true }],
  });
  qb = await mountQueryBuilder(host, { server, db, sql, results: true });
  const r = await dlg.result;
  qb.destroy();
  return typeof r === 'string' ? r : null;
}

/** Designer de Exibição: 4 painéis; Salvar gera CREATE VIEW (nova) ou ALTER VIEW (existente). */
export async function viewDesigner(server, db, obj = null) {
  const { mountQueryBuilder } = await import('./designer-query.js');
  let schema = obj?.schema || 'dbo', name = obj?.name || null, existing = !!obj, doc, dirty = false, qb;
  let initial = '';
  if (obj) {
    try {
      const r = await studio.query(server, `SELECT m.definition FROM sys.sql_modules m WHERE m.object_id = OBJECT_ID(N'${q2(schema, name).replace(/'/g, "''")}')`, { db });
      const def = String(r[0]?.definition ?? '');
      // o designer edita o SELECT: tira o cabeçalho CREATE VIEW ... AS
      const m = /^[\s\S]*?\bAS\b\s*([\s\S]*)$/i.exec(replaceLeadingCreate(def, 'CREATE').sql);
      initial = (m ? m[1] : def).trim().replace(/;\s*$/, '');
    } catch (e) { return showError(e, 'Designer de Exibição'); }
  }
  const title = () => `${schema}.${name || 'Exibição_nova'} - ${server.name || server.host || ''}.${db}`;
  const host = h('div', { class: 'dsg-doc', style: 'flex:1;min-height:0' });

  async function save() {
    const select = qb.getSql().trim();
    if (!select) { await alertBox('A exibição não tem consulta. Adicione tabelas e colunas.', 'cas Management Studio', 'warning'); return false; }
    if (qb.isDetached?.()) { const a = await confirmBox('O SQL do painel não pôde ser analisado pelo designer gráfico. Salvar mesmo assim?', 'cas Management Studio', ['Sim', 'Não']); if (a !== 'Sim') return false; }
    if (!name) {
      const n = await promptBox('Digite um nome para a exibição:', 'View_1', 'Escolher Nome');
      if (n == null) return false;
      if (!n.trim()) return false;
      name = n.trim();
    }
    const verb = existing ? 'ALTER' : 'CREATE';
    const text = `${verb} VIEW ${q2(schema, name)} AS\n${select.replace(/;\s*$/, '')}`;
    try {
      await studio.exec(server, text, { db });
    } catch (e) { if (!existing) name = null; await showError(e, 'Salvar Exibição'); return false; }
    existing = true; dirty = false; doc?.setDirty?.(false); doc?.setTitle?.(title());
    studio.emit('objects-changed', { server, db, folder: 'views' });
    toast(`Exibição ${schema}.${name} salva.`, 'ok');
    return true;
  }

  const saveBtn = h('button', { class: 'btn primary', style: 'margin:4px', onclick: () => save() }, 'Salvar (Ctrl+S)');
  host.addEventListener('keydown', (e) => { if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') { e.preventDefault(); save(); } });

  doc = await studio.openDocument({
    id: `view-designer:${server.id || server.name}:${db}:${obj ? `${schema}.${name}` : `nova-${Date.now()}`}`, title: title(), icon: 'view',
    render: async (container, d) => {
      doc = d;
      container.append(h('div', { class: 'dsg-doc' }, h('div', { style: 'display:flex;align-items:center' }, saveBtn,
        h('span', { class: 'hint' }, existing ? 'Alterações geram ALTER VIEW.' : 'A exibição será criada com CREATE VIEW ao salvar.')), host));
      qb = await mountQueryBuilder(host, { server, db, sql: initial, results: true, onSql: () => { if (!dirty) { dirty = true; doc?.setDirty?.(true); } } });
    },
    onClose: async () => {
      if (!dirty) return true;
      const r = await confirmBox(`Salvar as alterações em ${schema}.${name || 'a exibição'}?`, 'cas Management Studio', ['Sim', 'Não', 'Cancelar']);
      if (r === 'Sim') return !!(await save());
      return r === 'Não';
    },
  });
  return doc;
}

export { qn };
