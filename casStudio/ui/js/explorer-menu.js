// Menus de contexto do Pesquisador de Objetos (e dos Detalhes). Ações chamam módulos de outros agentes via studio.invoke.
import { alertBox, copyText, toast, showError, errText, showDialog, select, h, field } from './ui.js';
import { studio } from './studio.js';
import * as S from './explorer-sql.js';
import * as D from './explorer-dialogs.js';
import * as A from './explorer-actions.js';
import { q2 } from './sql.js';
import { openProperties } from './explorer-propdlg.js';

const inv = (mod, fn, ...args) => studio.invoke(mod, fn, ...args);
const warn = (text) => () => alertBox(text, 'cas Management Studio', 'warning');
const NOT_SUP = 'Este recurso não é suportado pelo casSQL.';
const SERVICE = 'O serviço do casSQL é gerenciado pelo sistema operacional (serviço do Windows, launchd ou systemd). Use o gerenciador de serviços do sistema para iniciar, parar ou reiniciar.';
const reportCache = new Map();

const cleanup = (items) => {
  const out = [];
  for (const it of items) {
    if (it == null || it === false) continue;
    if (it === '-' && (!out.length || out[out.length - 1] === '-')) continue;
    out.push(it);
  }
  while (out.length && out[out.length - 1] === '-') out.pop();
  return out;
};

const ACTION_LABEL = { CREATE: 'CREATE Para', ALTER: 'ALTER Para', DROP: 'DROP Para', DROP_CREATE: 'DROP e CREATE Para', SELECT: 'SELECT Para', INSERT: 'INSERT Para', UPDATE: 'UPDATE Para', DELETE: 'DELETE Para', EXECUTE: 'EXECUTE Para' };
const TARGETS = [['window', 'Nova Janela do Editor de Consultas', 'newQuery'], ['file', 'Arquivo...', 'save'], ['clipboard', 'Área de Transferência', 'copy']];

function scriptItems(sel, actions, label) {
  const obj = S.scriptObj(sel);
  return {
    text: label, icon: 'script',
    submenu: actions.map((a) => ({
      text: ACTION_LABEL[a], disabled: a === 'ALTER' && sel.kind === 'table' && false,
      submenu: TARGETS.map(([t, text, ic]) => ({ text, icon: ic, onClick: () => inv('./scripting.js', 'scriptAs', sel.server, sel.db, obj, a, t) })),
    })),
  };
}

const SCRIPT_LABEL = { table: 'da Tabela', view: 'da Exibição', procedure: 'do Procedimento Armazenado', function: 'da Função', trigger: 'do Gatilho', synonym: 'do Sinônimo', sequence: 'da Sequência', type: 'do Tipo',
  index: 'do Índice', key: 'da Chave', constraint: 'da Restrição', statistic: 'da Estatística', user: 'do Usuário', role: 'da Fun\u00e7\u00e3o', schema: 'do Esquema', login: 'do Logon', job: 'do Trabalho',
  database: 'do Banco de Dados', column: 'da Coluna', 'server-role': 'da Função de Servidor', credential: 'da Credencial', 'linked-server': 'do Servidor Vinculado',
  assembly: 'do Assembly', 'message-type': 'do Tipo de Mensagem', contract: 'do Contrato', queue: 'da Fila', service: 'do Serviço' };
const scriptMenu = (sel, actions) => scriptItems(sel, actions, `Gerar Script ${SCRIPT_LABEL[sel.kind] || 'do Objeto'} como`);

const tableObj = (sel) => ({ schema: sel.schema, name: sel.parentName ?? sel.name, type: 'TABLE' });
const selObj = (sel) => ({ schema: sel.schema, name: sel.name, type: S.SCRIPT_TYPE[sel.kind]?.[0] || sel.kind.toUpperCase() });
const newQuery = (sel) => studio.openQuery({ server: sel.server, db: sel.db && sel.kind !== 'server' ? sel.db : undefined });
const topN = (k, d) => Number(studio.settings?.explorer?.[k]) || d;
const copyName = (sel) => ({ text: 'Copiar', icon: 'copy', onClick: () => copyText(sel.kind === 'server' ? sel.server.name : sel.name || sel.label) });
const templateQuery = async (sel, id) => {
  const text = await inv('./templates.js', 'templateText', id);
  if (typeof text === 'string') await studio.openQuery({ server: sel.server, db: sel.db || undefined, text });
};

async function trustScript(sel) {
  const { server, db, name } = sel;
  try {
    const r = await studio.query(server, S.assemblyHashSql(name), { db });
    await studio.openQuery({ server, db, text: S.assemblyTrustSql(name, r[0]?.hash) });
  } catch (e) { showError(e); }
}

async function reportsFor(sel) {
  const key = `${sel.server.id}|${sel.db || ''}`;
  if (!reportCache.has(key)) {
    let items = [];
    try { const r = await inv('./admin/server.js', 'reportMenuItems', sel.server, sel.db || undefined); if (Array.isArray(r)) items = r; } catch { /* sem relatórios */ }
    reportCache.set(key, items);
  }
  const items = reportCache.get(key);
  return { text: 'Relatórios', icon: 'report', submenu: items.length ? items : [{ text: '(Relatórios indisponíveis)', disabled: true }] };
}

async function pickDatabase(server) {
  const rows = await studio.query(server, "SELECT name FROM sys.databases WHERE source_database_id IS NULL ORDER BY name");
  const sel = select(rows.map((r) => r.name), rows.find((r) => r.name !== 'master')?.name || rows[0]?.name);
  const r = await showDialog({ title: 'Fazer Backup de um Banco de Dados', width: 420, resizable: false, content: h('div', { class: 'form' }, field('Banco de dados', sel)),
    buttons: [{ text: 'OK', primary: true, onClick: () => sel.value }, { text: 'Cancelar', cancel: true }] }).result;
  return typeof r === 'string' ? r : null;
}

const refreshItem = (sel, ctx) => ({ text: 'Atualizar', icon: 'refresh', shortcut: 'F5', onClick: () => ctx.refresh(sel) });
const propsItem = (sel) => ({ text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => openProperties(sel) });
const renameItem = (sel) => ({ text: 'Renomear', icon: 'edit', shortcut: 'F2', disabled: sel.system || !S.canRename(sel.kind), title: ['sequence', 'type', 'synonym'].includes(sel.kind) ? 'O casSQL não renomeia este tipo de objeto' : '', onClick: () => A.renameObject(sel) });
const deleteItem = (sel) => ({ text: 'Excluir', icon: 'delete', shortcut: 'Del', disabled: sel.system || !S.dropSql(sel), onClick: () => A.deleteObjects([sel]) });
const depsItem = (sel) => ({ text: 'Exibir Dependências', icon: 'diagram', onClick: () => D.dependenciesDialog(sel) });
const psItem = () => ({ text: 'Iniciar PowerShell', onClick: warn('O PowerShell do SQL Server (SQLPS) não está disponível para o casSQL. Use o PowerShell do sistema com o cassql-cli.') });
const policies = () => ({ text: 'Políticas', submenu: [{ text: 'Avaliar', onClick: warn(NOT_SUP + ' O Gerenciamento Baseado em Políticas não existe no casSQL.') }, { text: 'Categorias', onClick: warn(NOT_SUP) }] });
const filterItems = (sel, ctx) => ctx.filterTarget(sel) ? {
  text: 'Filtro', icon: 'filter', submenu: [{ text: 'Configurações de Filtro...', icon: 'filter', onClick: () => ctx.filter(sel) },
    { text: 'Remover Filtro', disabled: !ctx.filterActive(sel), onClick: () => ctx.clearFilter(sel) }],
} : null;
const modify = (sel) => ({ text: 'Modificar', icon: 'edit', onClick: () => inv('./scripting.js', 'scriptAs', sel.server, sel.db, S.scriptObj(sel), 'ALTER', 'window') });
const selectTop = (sel) => ({ text: `Selecionar as ${topN('selectTopN', 1000)} Linhas Superiores`, icon: 'grid', onClick: () => inv('./editdata.js', 'selectTopRows', sel.server, sel.db, selObj(sel), topN('selectTopN', 1000)) });
const editTop = (sel) => ({ text: `Editar as ${topN('editTopN', 200)} Linhas Superiores`, icon: 'edit', onClick: () => inv('./editdata.js', 'editTopRows', sel.server, sel.db, selObj(sel), topN('editTopN', 200)) });

export function defaultAction(sel) {
  switch (sel.kind) {
    case 'error-log': inv('./admin/server.js', 'errorLogViewer', sel.server, sel.name === '0' ? undefined : Number(sel.name)).catch(showError); return true;
    case 'job-activity': inv('./admin/agent.js', 'jobActivityMonitor', sel.server).catch(showError); return true;
    case 'query-report': inv('./admin/query-store-report.js', 'openQueryReport', sel.server, sel.db, sel.name).catch(showError); return true;
    case 'ha-dashboard': case 'ha-replica': inv('./admin/ha.js', 'haDashboard', sel.server).catch(showError); return true;
    case 'diagram': inv('./diagram.js', 'openDiagram', sel.server, sel.db, sel.name).catch(showError); return true;
    default: return false;
  }
}

/** Itens do menu para uma seleção. ctx: {refresh, filter, clearFilter, filterActive, filterTarget, reconnect, isDead}. */
export async function menuFor(sel, ctx) {
  const { server, db } = sel;
  const rep = () => reportsFor(sel);
  const R = refreshItem(sel, ctx), P = propsItem(sel);
  const folderNew = (text, onClick, extra = []) => cleanup([{ text, icon: 'add', onClick }, '-', ...extra, filterItems(sel, ctx), '-', R]);
  switch (sel.kind) {
    case 'server': return cleanup([
      ctx.isDead(sel) ? { text: 'Reconectar', icon: 'connect', onClick: () => ctx.reconnect(sel) } : { text: 'Conectar', icon: 'connect', onClick: () => studio.connectDialog() },
      { text: 'Desconectar', icon: 'disconnect', onClick: () => studio.disconnectServer(server) }, '-',
      { text: 'Registrar...', icon: 'registered', onClick: warn('Para registrar o servidor, abra Servidores Registrados (Ctrl+Alt+G) e use Novo Registro de Servidor.') },
      { text: 'Nova Consulta', icon: 'newQuery', shortcut: 'Ctrl+N', onClick: () => newQuery(sel) },
      { text: 'Monitor de Atividades', icon: 'activity', onClick: () => inv('./admin/server.js', 'activityMonitor', server) }, '-',
      { text: 'Iniciar', onClick: warn(SERVICE) }, { text: 'Parar', onClick: warn(SERVICE) }, { text: 'Reiniciar', onClick: warn(SERVICE) }, '-',
      policies(), { text: 'Facetas', onClick: () => inv('./admin/server.js', 'serverProperties', server) }, psItem(), await rep(), '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/server.js', 'serverProperties', server) }]);
    case 'databases': return cleanup([
      { text: 'Novo Banco de Dados...', icon: 'add', onClick: () => inv('./admin/database.js', 'newDatabase', server) },
      { text: 'Anexar...', onClick: () => inv('./admin/database.js', 'attachDatabase', server) },
      { text: 'Restaurar Banco de Dados...', icon: 'restore', onClick: () => inv('./admin/database.js', 'restoreDatabase', server) },
      { text: 'Restaurar Arquivos e Grupos de Arquivos...', onClick: () => inv('./admin/database.js', 'restoreDatabase', server) }, '-',
      { text: 'Importar Aplicativo da Camada de Dados...', onClick: warn(NOT_SUP + ' (aplicativos da camada de dados / .bacpac).') },
      { text: 'Implantar Banco de Dados no Microsoft Azure SQL Database...', onClick: warn(NOT_SUP) }, '-', psItem(), await rep(), filterItems(sel, ctx), '-', R]);
    case 'database': {
      const offline = String(sel.extra?.state_desc || 'ONLINE').toUpperCase() !== 'ONLINE';
      const sysdb = sel.system;
      return cleanup([
        { text: 'Novo Banco de Dados...', icon: 'add', onClick: () => inv('./admin/database.js', 'newDatabase', server) },
        { text: 'Nova Consulta', icon: 'newQuery', shortcut: 'Ctrl+N', disabled: offline, onClick: () => studio.openQuery({ server, db: sel.name }) },
        offline ? null : scriptMenu({ ...sel, db: sel.name }, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
        { text: 'Tarefas', icon: 'tools', submenu: cleanup([
          { text: 'Desanexar...', disabled: sysdb, onClick: () => inv('./admin/database.js', 'detachDatabase', server, sel.name) },
          { text: 'Colocar Offline', disabled: offline || sysdb, onClick: () => inv('./admin/database.js', 'takeOffline', server, sel.name) },
          { text: 'Colocar Online', disabled: !offline, onClick: () => inv('./admin/database.js', 'bringOnline', server, sel.name) }, '-',
          { text: 'Reduzir', submenu: [{ text: 'Banco de Dados', onClick: () => inv('./admin/database.js', 'shrinkDatabase', server, sel.name) }, { text: 'Arquivos', onClick: () => inv('./admin/database.js', 'shrinkFiles', server, sel.name) }] }, '-',
          { text: 'Fazer Backup...', icon: 'backup', onClick: () => inv('./admin/database.js', 'backupDatabase', server, sel.name) },
          { text: 'Restaurar', submenu: [{ text: 'Banco de Dados...', icon: 'restore', onClick: () => inv('./admin/database.js', 'restoreDatabase', server, sel.name) }] }, '-',
          { text: 'Gerar Scripts...', icon: 'script', disabled: offline, onClick: () => inv('./scripting.js', 'generateScriptsWizard', server, sel.name) },
          { text: 'Importar Arquivo Simples...', disabled: offline, onClick: () => inv('./admin/database.js', 'importFlatFile', server, sel.name) },
          { text: 'Importar Dados...', disabled: offline, onClick: () => inv('./admin/database.js', 'exportData', server, sel.name) },
          { text: 'Exportar Dados...', disabled: offline, onClick: () => inv('./admin/database.js', 'exportData', server, sel.name) }, '-',
          { text: 'Verificar Integridade do Banco de Dados (DBCC CHECKDB)', disabled: offline, onClick: () => inv('./admin/database.js', 'checkDatabase', server, sel.name) }]) },
        { text: 'Livro-Razão', disabled: offline, submenu: [
          { text: 'Gerar Digest', onClick: () => studio.openQuery({ server, db: sel.name, text: S.ledgerDigestSql(), execute: true }) },
          { text: 'Verificar Livro-Razão...', onClick: () => studio.openQuery({ server, db: sel.name, text: S.ledgerVerifySql() }) }] },
        policies(), { text: 'Facetas', onClick: () => inv('./admin/database.js', 'databaseProperties', server, sel.name) }, psItem(), await reportsFor({ ...sel, db: sel.name }), '-',
        renameItem(sel), deleteItem(sel), '-', R,
        { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/database.js', 'databaseProperties', server, sel.name) }]);
    }
    case 'folder': return folderMenu(sel, ctx, folderNew, rep);
    case 'table': {
      const o = selObj(sel);
      return cleanup([
        { text: 'Nova Tabela...', icon: 'add', onClick: () => inv('./designer.js', 'tableDesigner', server, db, null) },
        { text: 'Design', icon: 'edit', onClick: () => inv('./designer.js', 'tableDesigner', server, db, o) }, selectTop(sel), editTop(sel), '-',
        scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE', 'SELECT', 'INSERT', 'UPDATE', 'DELETE']), depsItem(sel), '-',
        { text: 'Criptografia', submenu: [{ text: 'Criptografar Colunas...', onClick: warn(NOT_SUP + ' (Always Encrypted).') }] },
        { text: 'Armazenamento', submenu: [{ text: 'Gerenciar Compactação...', onClick: warn(NOT_SUP) }] }, policies(), { text: 'Facetas', onClick: () => openProperties(sel) }, psItem(),
        { text: 'Relatórios', icon: 'report', submenu: [{ text: 'Uso do Disco pela Tabela', onClick: () => inv('./admin/server.js', 'standardReport', server, 'Uso do Disco por Tabela', db) }] }, '-',
        renameItem(sel), deleteItem(sel), '-', R, P]);
    }
    case 'view': return cleanup([
      { text: 'Nova Exibição...', icon: 'add', onClick: () => inv('./designer.js', 'viewDesigner', server, db, null) },
      { text: 'Design', icon: 'edit', onClick: () => inv('./designer.js', 'viewDesigner', server, db, selObj(sel)) }, selectTop(sel), editTop(sel), '-',
      scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE', 'SELECT', 'INSERT', 'UPDATE', 'DELETE']), depsItem(sel), '-', policies(), { text: 'Facetas', onClick: () => openProperties(sel) }, psItem(), '-',
      renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'procedure': return cleanup([
      { text: 'Novo Procedimento Armazenado...', icon: 'add', onClick: () => templateQuery(sel, 'procedure') }, modify(sel),
      { text: 'Executar Procedimento Armazenado...', icon: 'execute', onClick: () => D.execProcDialog(server, db, sel.schema, sel.name) }, '-',
      scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE', 'EXECUTE']), depsItem(sel), '-', policies(), psItem(), '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'function': return cleanup([
      { text: 'Nova', icon: 'add', submenu: [{ text: 'Função com Valor Escalar...', onClick: () => templateQuery(sel, 'function-scalar') },
        { text: 'Função com Valor de Tabela Embutida...', onClick: () => templateQuery(sel, 'function-inline') }, { text: 'Função com Valor de Tabela de Várias Instruções...', onClick: () => templateQuery(sel, 'function-table') }] },
      modify(sel), '-', scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE', 'SELECT']), depsItem(sel), '-', policies(), psItem(), '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'trigger': {
      const dbLevel = !sel.parentName;
      return cleanup([
        dbLevel ? { text: 'Novo Gatilho de Banco de Dados...', icon: 'add', onClick: () => templateQuery(sel, 'trigger-ddl') } : { text: 'Novo Gatilho...', icon: 'add', onClick: () => templateQuery(sel, 'trigger-dml') },
        modify(sel), '-', scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE']), '-',
        { text: sel.disabled ? 'Habilitar' : 'Desabilitar', icon: 'trigger', onClick: () => A.doTriggerState(sel, !!sel.disabled) }, '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    }
    case 'synonym': return cleanup([{ text: 'Novo Sinônimo...', icon: 'add', onClick: () => templateQuery(sel, 'synonym') }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), depsItem(sel), '-', deleteItem(sel), '-', R, P]);
    case 'sequence': return cleanup([{ text: 'Nova Sequência...', icon: 'add', onClick: () => templateQuery(sel, 'sequence') }, modify(sel), '-', scriptMenu(sel, ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE']), depsItem(sel), '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'type': return cleanup([{ text: 'Novo Tipo...', icon: 'add', onClick: () => templateQuery(sel, sel.objectType === 'TT' ? 'table-type' : 'type') }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'assembly': return cleanup([scriptMenu(sel, ['CREATE', 'DROP']), '-',
      { text: 'Exibir Dependentes', icon: 'diagram', onClick: () => studio.openQuery({ server, db, text: S.assemblyDependentsSql(sel.name), execute: true }) },
      { text: 'Exibir Hash e Confiança', icon: 'security', onClick: () => studio.openQuery({ server, db, text: S.assemblyTrustInfoSql(sel.name), execute: true }) },
      { text: 'Gerar Script de Confiança', icon: 'script', onClick: () => trustScript(sel) }, '-', deleteItem(sel), '-', R, P]);
    case 'message-type': case 'contract': case 'service':
      return cleanup([scriptMenu(sel, ['CREATE', 'DROP']), '-', sel.system ? null : deleteItem(sel), '-', R]);
    case 'queue': return cleanup([
      { text: 'Selecionar as 1000 Primeiras Linhas', icon: 'grid', onClick: () => studio.openQuery({ server, db, text: `SELECT TOP (1000) * FROM ${q2(sel.schema, sel.name)}`, execute: true }) },
      { text: sel.disabled ? 'Habilitar Fila' : 'Desabilitar Fila', onClick: () => A.doQueueState(sel, !!sel.disabled) }, '-',
      scriptMenu(sel, ['CREATE', 'DROP']), '-', sel.system ? null : deleteItem(sel), '-', R]);
    case 'column': {
      const t = tableObj(sel);
      return cleanup([{ text: 'Nova Coluna...', icon: 'add', onClick: () => inv('./designer.js', 'tableDesigner', server, db, t) }, { text: 'Modificar', icon: 'edit', onClick: () => inv('./designer.js', 'tableDesigner', server, db, t) }, '-',
        renameItem(sel), deleteItem(sel), '-', R, P]);
    }
    case 'key': case 'constraint': {
      const t = tableObj(sel);
      return cleanup([{ text: 'Nova ...', icon: 'add', onClick: () => inv('./designer.js', 'tableDesigner', server, db, t) }, { text: 'Modificar', icon: 'edit', onClick: () => inv('./designer.js', 'tableDesigner', server, db, t) }, '-',
        scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    }
    case 'index': return cleanup([
      { text: 'Novo Índice...', icon: 'add', onClick: () => D.newIndexDialog(server, db, sel.schema, sel.parentName) }, '-',
      scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      { text: 'Recompilar', onClick: () => A.doIndexAction(sel, 'rebuild') }, { text: 'Reorganizar', onClick: () => A.doIndexAction(sel, 'reorganize') },
      sel.disabled ? { text: 'Habilitar', onClick: () => A.doIndexAction(sel, 'rebuild') } : { text: 'Desabilitar', onClick: () => A.doIndexAction(sel, 'disable') }, '-',
      renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'statistic': return cleanup([{ text: 'Nova Estatística...', icon: 'add', onClick: () => templateQuery(sel, 'statistics') }, scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      { text: 'Atualizar Estatísticas', onClick: () => A.doStats(sel, sel.name) }, '-', renameItem(sel), deleteItem(sel), '-', R, P]);
    case 'parameter': return [copyName(sel), '-', R];
    case 'user': return cleanup([{ text: 'Novo Usuário...', icon: 'add', onClick: () => inv('./admin/security.js', 'userProperties', server, db, null) }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      renameItem(sel), deleteItem(sel), '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'userProperties', server, db, sel.name) }]);
    case 'role': return cleanup([{ text: 'Nova Função de Banco de Dados...', icon: 'add', onClick: () => inv('./admin/security.js', 'databaseRoleProperties', server, db, null) }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      renameItem(sel), deleteItem(sel), '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'databaseRoleProperties', server, db, sel.name) }]);
    case 'schema': return cleanup([{ text: 'Novo Esquema...', icon: 'add', onClick: () => inv('./admin/security.js', 'schemaProperties', server, db, null) }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      deleteItem(sel), '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'schemaProperties', server, db, sel.name) }]);
    case 'login': return cleanup([{ text: 'Novo Logon...', icon: 'add', onClick: () => inv('./admin/security.js', 'loginProperties', server, null) }, '-', scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-',
      renameItem(sel), { text: 'Excluir', icon: 'delete', shortcut: 'Del', disabled: sel.name === 'sa', onClick: () => A.deleteObjects([sel]) }, '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'loginProperties', server, sel.name) }]);
    case 'server-role': return cleanup([{ text: 'Nova Função de Servidor...', icon: 'add', onClick: () => inv('./admin/security.js', 'serverRoleProperties', server, null) }, '-',
      deleteItem(sel), '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'serverRoleProperties', server, sel.name) }]);
    case 'credential': return cleanup([{ text: 'Nova Credencial...', icon: 'add', onClick: () => inv('./admin/security.js', 'credentialProperties', server, null) }, '-', deleteItem(sel), '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/security.js', 'credentialProperties', server, sel.name) }]);
    case 'backup-device': return cleanup([{ text: 'Novo Dispositivo de Backup...', icon: 'add', onClick: () => inv('./admin/database.js', 'backupDeviceProperties', server, null) },
      { text: 'Fazer Backup de um Banco de Dados...', icon: 'backup', onClick: async () => { const d = await pickDatabase(server); if (d) await inv('./admin/database.js', 'backupDatabase', server, d); } }, '-',
      deleteItem(sel), '-', R, { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/database.js', 'backupDeviceProperties', server, sel.name) }]);
    case 'linked-server': return cleanup([{ text: 'Novo Servidor Vinculado...', icon: 'add', onClick: () => templateQuery(sel, 'linked-server') }, '-', deleteItem(sel), '-', R, P]);
    case 'job': return cleanup([
      { text: 'Iniciar Trabalho na Etapa...', icon: 'execute', onClick: () => inv('./admin/agent.js', 'startJob', server, sel.name) },
      { text: 'Parar Trabalho', icon: 'stop', onClick: () => inv('./admin/agent.js', 'stopJob', server, sel.name) }, '-',
      { text: sel.disabled ? 'Habilitar' : 'Desabilitar', onClick: () => inv('./admin/agent.js', 'enableJob', server, sel.name, !!sel.disabled).then(() => studio.emit('objects-changed', { server, folder: 'jobs' })) },
      { text: 'Exibir Histórico', icon: 'log', onClick: () => inv('./admin/agent.js', 'jobHistory', server, sel.name) }, '-',
      scriptMenu(sel, ['CREATE', 'DROP', 'DROP_CREATE']), '-', renameItem(sel), deleteItem(sel), '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/agent.js', 'jobProperties', server, sel.name) }]);
    case 'operator': return cleanup([{ text: 'Novo Operador...', icon: 'add', onClick: () => inv('./admin/agent.js', 'operatorProperties', server, null) }, '-', deleteItem(sel), '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/agent.js', 'operatorProperties', server, sel.name) }]);
    case 'alert': return cleanup([{ text: 'Novo Alerta...', icon: 'add', onClick: () => inv('./admin/agent.js', 'alertProperties', server, null) }, '-', deleteItem(sel), '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/agent.js', 'alertProperties', server, sel.name) }]);
    case 'agent': return cleanup([
      { text: 'Iniciar', onClick: warn(SERVICE) }, { text: 'Parar', onClick: warn(SERVICE) }, { text: 'Reiniciar', onClick: warn(SERVICE) }, '-',
      { text: 'Novo', icon: 'add', submenu: [{ text: 'Trabalho...', onClick: () => inv('./admin/agent.js', 'jobProperties', server, null) }, { text: 'Alerta...', onClick: () => inv('./admin/agent.js', 'alertProperties', server, null) },
        { text: 'Operador...', onClick: () => inv('./admin/agent.js', 'operatorProperties', server, null) }] },
      { text: 'Monitor de Atividade de Trabalho', icon: 'activity', onClick: () => inv('./admin/agent.js', 'jobActivityMonitor', server) },
      { text: 'Exibir Histórico do Trabalho', icon: 'log', onClick: () => inv('./admin/agent.js', 'jobHistory', server, null) },
      { text: 'Reciclar Log do Agent', icon: 'refresh', onClick: () => inv('./admin/server.js', 'recycleErrorLog', server, 2) }, '-', R,
      { text: 'Propriedades', icon: 'properties', shortcut: 'F4', onClick: () => inv('./admin/agent.js', 'agentProperties', server) }]);
    case 'job-activity': return [{ text: 'Abrir', icon: 'activity', onClick: () => defaultAction(sel) }, '-', R];
    case 'error-log': return cleanup([{ text: 'Exibir Log do SQL Server', icon: 'log', onClick: () => defaultAction(sel) }, '-', R]);
    case 'query-report': return [{ text: 'Abrir', icon: 'report', onClick: () => defaultAction(sel) }, '-', R];
    case 'ha-dashboard': case 'ha-replica': return cleanup([{ text: 'Abrir Painel do Cluster', icon: 'activity', onClick: () => defaultAction(sel) }, sel.kind === 'ha-replica' ? copyName(sel) : null, '-', R]);
    case 'diagram': return cleanup([{ text: 'Modificar', icon: 'edit', onClick: () => defaultAction(sel) },
      { text: 'Excluir', icon: 'delete', shortcut: 'Del', onClick: () => A.confirmRun(`Excluir o diagrama "${sel.name}"?`, async () => { await inv('./diagram.js', 'deleteDiagram', server, db, sel.name); await studio.explorer?.reload(sel.node.parent); }) }, '-', R]);
    case 'info': case 'error': return sel.kind === 'error' ? [{ text: 'Atualizar', icon: 'refresh', onClick: () => ctx.refresh(sel) }] : [];
    default: return cleanup([copyName(sel), '-', R, P]);
  }
}

function folderMenu(sel, ctx, folderNew, rep) {
  const { server, db } = sel;
  const R = refreshItem(sel, ctx);
  const f = sel.folder;
  const [fn] = [f];
  switch (true) {
    case f === 'tables': return rep().then((r) => cleanup([
      { text: 'Nova', icon: 'add', submenu: [{ text: 'Tabela...', onClick: () => inv('./designer.js', 'tableDesigner', server, db, null) },
        { text: 'Tabela de Grafo...', onClick: warn(NOT_SUP + ' (tabelas de grafo).') }, { text: 'Tabela Temporal com Versão do Sistema...', onClick: () => templateQuery(sel, 'table') }] },
      '-', filterItems(sel, ctx), psItem(), r, '-', R]));
    case f === 'views': return Promise.resolve(folderNew('Nova Exibição...', () => inv('./designer.js', 'viewDesigner', server, db, null)));
    case f === 'synonyms': return Promise.resolve(folderNew('Novo Sinônimo...', () => templateQuery(sel, 'synonym')));
    case f === 'procedures': return Promise.resolve(folderNew('Novo Procedimento Armazenado...', () => templateQuery(sel, 'procedure')));
    case f === 'functions' || fn.startsWith('functions-') && fn !== 'functions-system': return Promise.resolve(cleanup([
      { text: 'Nova', icon: 'add', submenu: [{ text: 'Função com Valor Escalar...', onClick: () => templateQuery(sel, 'function-scalar') }, { text: 'Função com Valor de Tabela Embutida...', onClick: () => templateQuery(sel, 'function-inline') },
        { text: 'Função com Valor de Tabela de Várias Instruções...', onClick: () => templateQuery(sel, 'function-table') }] }, '-', filterItems(sel, ctx), '-', R]));
    case f === 'db-triggers': return Promise.resolve(folderNew('Novo Gatilho de Banco de Dados...', () => templateQuery(sel, 'trigger-ddl')));
    case f === 'types-udt': return Promise.resolve(folderNew('Novo Tipo de Dados Definido pelo Usuário...', () => templateQuery(sel, 'type')));
    case f === 'types-table': return Promise.resolve(folderNew('Novo Tipo de Tabela Definido pelo Usuário...', () => templateQuery(sel, 'table-type')));
    case f === 'sequences': return Promise.resolve(folderNew('Nova Sequência...', () => templateQuery(sel, 'sequence')));
    case f === 'users': return Promise.resolve(folderNew('Novo Usuário...', () => inv('./admin/security.js', 'userProperties', server, db, null)));
    case f === 'db-roles' || f === 'app-roles' || f === 'roles': return Promise.resolve(folderNew('Nova Função de Banco de Dados...', () => inv('./admin/security.js', 'databaseRoleProperties', server, db, null)));
    case f === 'schemas': return Promise.resolve(folderNew('Novo Esquema...', () => inv('./admin/security.js', 'schemaProperties', server, db, null)));
    case f === 'logins': return Promise.resolve(folderNew('Novo Logon...', () => inv('./admin/security.js', 'loginProperties', server, null)));
    case f === 'server-roles': return Promise.resolve(folderNew('Nova Função de Servidor...', () => inv('./admin/security.js', 'serverRoleProperties', server, null)));
    case f === 'credentials': return Promise.resolve(folderNew('Nova Credencial...', () => inv('./admin/security.js', 'credentialProperties', server, null)));
    case f === 'backup-devices': return Promise.resolve(folderNew('Novo Dispositivo de Backup...', () => inv('./admin/database.js', 'backupDeviceProperties', server, null)));
    case f === 'linked-servers': return Promise.resolve(folderNew('Novo Servidor Vinculado...', () => templateQuery(sel, 'linked-server')));
    case f === 'jobs': return Promise.resolve(folderNew('Novo Trabalho...', () => inv('./admin/agent.js', 'jobProperties', server, null), [
      { text: 'Monitor de Atividade de Trabalho', icon: 'activity', onClick: () => inv('./admin/agent.js', 'jobActivityMonitor', server) }, { text: 'Exibir Histórico', icon: 'log', onClick: () => inv('./admin/agent.js', 'jobHistory', server, null) }, '-']));
    case f === 'operators': return Promise.resolve(folderNew('Novo Operador...', () => inv('./admin/agent.js', 'operatorProperties', server, null)));
    case f === 'alerts': return Promise.resolve(folderNew('Novo Alerta...', () => inv('./admin/agent.js', 'alertProperties', server, null)));
    case f === 'diagrams': return Promise.resolve(folderNew('Novo Diagrama de Banco de Dados', () => inv('./diagram.js', 'openDiagram', server, db, null)));
    case f === 'error-logs': return Promise.resolve(cleanup([{ text: 'Exibir', submenu: [{ text: 'Log do SQL Server', icon: 'log', onClick: () => inv('./admin/server.js', 'errorLogViewer', server) }] },
      { text: 'Reciclar Log do Servidor', icon: 'refresh', onClick: () => inv('./admin/server.js', 'recycleErrorLog', server, 1) }, '-', R]));
    case f === 'columns': return Promise.resolve(cleanup([{ text: 'Nova Coluna...', icon: 'add', disabled: !['table'].includes(sel.node?.parent?.d.kind), onClick: () => inv('./designer.js', 'tableDesigner', server, db, { schema: sel.schema, name: sel.parentName, type: 'TABLE' }) }, '-', R]));
    case f === 'keys': return Promise.resolve(cleanup([{ text: 'Nova Chave...', icon: 'add', onClick: () => inv('./designer.js', 'tableDesigner', server, db, { schema: sel.schema, name: sel.parentName, type: 'TABLE' }) }, '-', R]));
    case f === 'constraints': return Promise.resolve(cleanup([{ text: 'Nova Restrição...', icon: 'add', onClick: () => inv('./designer.js', 'tableDesigner', server, db, { schema: sel.schema, name: sel.parentName, type: 'TABLE' }) }, '-', R]));
    case f === 'table-triggers': return Promise.resolve(cleanup([{ text: 'Novo Gatilho...', icon: 'add', onClick: () => templateQuery(sel, 'trigger-dml') }, '-', R]));
    case f === 'indexes': return Promise.resolve(cleanup([
      { text: 'Novo Índice...', icon: 'add', submenu: [{ text: 'Índice...', onClick: () => D.newIndexDialog(server, db, sel.schema, sel.parentName) }] },
      '-', { text: 'Reorganizar Tudo...', onClick: () => A.confirmRun('Reorganizar todos os índices da tabela?', () => A.doIndexAll({ ...sel }, 'reorganize')) },
      { text: 'Recompilar Tudo...', onClick: () => A.confirmRun('Recompilar todos os índices da tabela?', () => A.doIndexAll({ ...sel }, 'rebuild')) }, '-', R]));
    case f === 'stats': return Promise.resolve(cleanup([{ text: 'Nova Estatística...', icon: 'add', onClick: () => templateQuery(sel, 'statistics') },
      { text: 'Atualizar Estatísticas', onClick: () => A.doStats(sel, null) }, '-', R]));
    case f === 'availability': return Promise.resolve(cleanup([{ text: 'Abrir Painel do Cluster', icon: 'activity', onClick: () => inv('./admin/ha.js', 'haDashboard', server) }, '-', R]));
    case f === 'warn': return Promise.resolve([]);
    case f === 'empty': return Promise.resolve([]);
    default: return Promise.resolve(cleanup([R]));
  }
}

/** Menu para uma ou mais seleções → Promise<itens de ui.contextMenu>. */
export async function buildMenu(sels, ctx) {
  const c = { filterTarget: () => false, filterActive: () => false, filter() {}, clearFilter() {}, isDead: () => false, reconnect() {}, ...ctx };
  if (sels.length === 1) return menuFor(sels[0], c);
  const ok = sels.filter((s) => S.dropSql(s) || S.SCRIPT_TYPE[s.kind]);
  if (!ok.length) return [];
  const same = (sels.every((s) => s.server === sels[0].server) && sels.every((s) => (s.db || null) === (sels[0].db || null)));
  const scriptAll = (action) => async () => {
    const parts = [];
    for (const s of ok) parts.push(await inv('./scripting.js', 'getScript', s.server, s.db, S.scriptObj(s), action));
    const text = parts.filter((p) => typeof p === 'string').join('\nGO\n');
    if (text) await studio.openQuery({ server: sels[0].server, db: sels[0].db || undefined, text });
  };
  return cleanup([
    same ? { text: 'Gerar Script como', icon: 'script', submenu: [{ text: 'CREATE Para Nova Janela do Editor de Consultas', onClick: scriptAll('CREATE') }, { text: 'DROP Para Nova Janela do Editor de Consultas', onClick: scriptAll('DROP') },
      { text: 'DROP e CREATE Para Nova Janela do Editor de Consultas', onClick: scriptAll('DROP_CREATE') }] } : null, '-',
    { text: `Excluir (${sels.length} itens)`, icon: 'delete', shortcut: 'Del', disabled: sels.some((s) => s.system || !S.dropSql(s)), onClick: () => A.deleteObjects(sels) }, '-',
    { text: 'Atualizar', icon: 'refresh', shortcut: 'F5', onClick: async () => { for (const s of sels) await ctx.refresh(s); } }]);
}

/** Usada pelos Detalhes: itens de menu para uma seleção. ctx opcional (padrões: explorer do studio). */
export function contextMenuFor(sel, ctx = {}) {
  const ex = studio.explorer;
  return buildMenu([sel], {
    refresh: (s) => (s.node ? ex?.refreshNode(s.node) : studio.emit('objects-changed', { server: s.server, db: s.db })),
    ...ctx,
  });
}

export { toast, errText };

