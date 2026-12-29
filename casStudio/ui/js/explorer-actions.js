// Ações do Pesquisador de Objetos que executam T-SQL (renomear, excluir, índices, gatilhos, estatísticas).
import { h, showDialog, confirmBox, showError, errText, toast, input, field } from './ui.js';
import { studio } from './studio.js';
import * as S from './explorer-sql.js';
import { deleteDialog } from './explorer-dialogs.js';

const SERVER_LEVEL = new Set(['login', 'job', 'operator', 'alert', 'proxy', 'backup-device', 'credential', 'server-role', 'linked-server', 'database']);
export const execDb = (sel) => (SERVER_LEVEL.has(sel.kind) ? 'master' : sel.db || 'master');

/** Recarrega a pasta que contém o nó (ou o nó se ele não tem pai). */
export async function refreshAround(sel) {
  const ex = studio.explorer;
  const n = sel.node;
  if (!ex || !n) return;
  await ex.reload(n.parent || n);
}

export async function runDdl(sel, sql) {
  await studio.exec(sel.server, sql, { db: execDb(sel) });
}

// ---------------------------------------------------------------------------------------------
export async function renameObject(sel) {
  if (!S.canRename(sel.kind)) { toast('Este tipo de objeto não pode ser renomeado.', 'warning'); return; }
  if (sel.system) { toast('Objetos do sistema não podem ser renomeados.', 'warning'); return; }
  const box = input(sel.name, { style: 'width:100%' });
  const build = () => S.renameSql(sel, box.value);
  const ok = await showDialog({
    title: `Renomear ${S.KIND_LABEL[sel.kind] || ''} - ${sel.name}`, icon: 'edit', width: 480, resizable: false, server: sel.server, db: execDb(sel),
    content: h('div', { class: 'form' }, field('Novo nome', box),
      ['table', 'view', 'procedure', 'function', 'trigger', 'column', 'index', 'key', 'constraint', 'statistic'].includes(sel.kind)
        ? h('div', { class: 'oe-hint' }, 'Atenção: alterar qualquer parte do nome de um objeto pode quebrar scripts e procedimentos armazenados que o referenciam.') : null),
    script: async () => build() + ';\n',
    buttons: [{ text: 'OK', primary: true, onClick: async (dlg) => {
      const nn = box.value.trim();
      if (nn === sel.name) return null;
      const sql = build();
      dlg.setBusy(true);
      try { await runDdl(sel, sql); } finally { dlg.setBusy(false); }
      return nn;
    } }, { text: 'Cancelar', cancel: true }],
  }).result;
  if (!ok || ok === true) return;
  toast(`"${sel.name}" renomeado para "${ok}".`, 'ok');
  if (sel.kind === 'database') studio.emit('objects-changed', { server: sel.server, folder: 'databases' });
  else await refreshAround(sel);
}

// ---------------------------------------------------------------------------------------------
const MODULE_DELETE = {
  database: ['./admin/database.js', 'deleteDatabase', (s) => [s.server, s.name]],
  login: ['./admin/security.js', 'deleteLogin', (s) => [s.server, s.name]],
  job: ['./admin/agent.js', 'deleteJob', (s) => [s.server, s.name]],
};

export async function deleteObjects(sels) {
  sels = sels.filter((s) => s.kind !== 'server' && s.kind !== 'folder');
  if (!sels.length) return;
  if (sels.some((s) => s.system)) { toast('Objetos do sistema não podem ser excluídos.', 'warning'); return; }
  const bad = sels.find((s) => !S.dropSql(s));
  if (bad) { toast(`Excluir não está disponível para ${S.KIND_LABEL[bad.kind] || bad.kind}.`, 'warning'); return; }
  if (sels.length === 1 && MODULE_DELETE[sels[0].kind]) {
    const [mod, fn, args] = MODULE_DELETE[sels[0].kind];
    await studio.invoke(mod, fn, ...args(sels[0]));
    return;
  }
  const items = sels.map((sel) => ({ sel, sql: S.dropSql(sel) }));
  const done = await deleteDialog(items, (it) => runDdl(it.sel, it.sql), { server: sels[0].server, db: execDb(sels[0]) });
  if (!done) return;
  const parents = new Set(sels.map((s) => s.node?.parent).filter(Boolean));
  for (const p of parents) await studio.explorer?.reload(p);
  if (sels.some((s) => s.kind === 'database')) studio.emit('objects-changed', { server: sels[0].server, folder: 'databases' });
}

// ---------------------------------------------------------------------------------------------
export async function doIndexAction(sel, action) {
  const sql = S.alterIndexSql(sel.schema, sel.parentName, sel.name, action);
  await runDdl(sel, sql);
  toast(`Índice ${sel.name}: ${{ rebuild: 'recompilado', reorganize: 'reorganizado', disable: 'desabilitado' }[action]}.`, 'ok');
  await refreshAround(sel);
}

export async function doIndexAll(sel, action) {
  await runDdl(sel, S.alterIndexSql(sel.schema, sel.parentName, null, action));
  toast(action === 'rebuild' ? 'Todos os índices foram recompilados.' : 'Todos os índices foram reorganizados.', 'ok');
  if (sel.node) await studio.explorer?.reload(sel.node);
}

export async function doStats(sel, stat) {
  await runDdl(sel, S.updateStatsSql(sel.schema, sel.parentName || sel.name, stat));
  toast('Estatísticas atualizadas.', 'ok');
}

export async function doTriggerState(sel, enable) {
  await runDdl(sel, S.triggerStateSql(sel, enable));
  toast(`Gatilho ${sel.name} ${enable ? 'habilitado' : 'desabilitado'}.`, 'ok');
  await refreshAround(sel);
}

export async function doQueueState(sel, enable) {
  await runDdl(sel, S.queueStateSql(sel, enable));
  toast(`Fila ${sel.name} ${enable ? 'habilitada' : 'desabilitada'}.`, 'ok');
  await refreshAround(sel);
}

export async function confirmRun(message, fn, title = 'cas Management Studio') {
  const r = await confirmBox(message, title, ['Sim', 'Não']);
  if (r !== 'Sim') return;
  try { await fn(); } catch (e) { showError(e); }
}

export { errText };
