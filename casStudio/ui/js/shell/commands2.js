// Comandos: Consulta, Ferramentas, Janela, Ajuda.
import { studio } from '../studio.js';
import { toast, showDialog, h, icon, errText } from '../ui.js';
import { def } from './registry.js';
import { S } from './state.js';
import { docApi } from './docs.js';
import { activeQuery, openQuery, defaultTarget } from './queries.js';
import { hasQ, curServer, curDb } from './commands.js';
import { buildQueryShortcutSql } from './pure.js';
import { ed } from './editcmds.js';

const q = () => activeQuery();
const idle = () => !!q() && !q().isExecuting();
const connected = () => !!q()?.conn;

/** Atalhos de consulta (Alt+F1, Ctrl+1...): como no SSMS, executam NA janela atual sem tocar no texto do editor;
 *  o resultado substitui os painéis de resultados/mensagens dela. Sem janela de consulta ativa, abre uma nova. */
async function runShortcut(key) {
  const cmd = studio.settings.general.queryShortcuts?.[key];
  const qd = q();
  const sql = buildQueryShortcutSql(cmd, qd?.getSelectionText() || '');
  if (!sql) { toast(`O atalho ${key} não tem comando definido (Ferramentas > Opções > Ambiente > Teclado).`, 'info', 5000); return; }
  if (qd) {
    if (qd.isExecuting()) { toast('A janela de consulta já está executando.', 'warning'); return; }
    if (!qd.conn && !(await qd.connect())) return;
    if (typeof qd.runSql === 'function') { await qd.runSql(sql); qd.editor.focus?.(); return; }
  }
  // sem janela de consulta (ou QueryDocument antigo sem runSql): consulta nova com o comando
  const t = await openQuery({ server: qd?.server || defaultTarget()?.server, db: qd?.db || undefined, text: sql, execute: true, title: `${key}.sql` });
  if (!t) return;
  await t.ready;
  t.dirty = false;
  t.doc?.setDirty?.(false);
}
export function registerCommands2() {
  // ---- Consulta ----
  def('query.connect', 'Conectar', { icon: 'connect', enabled: () => !!q() && !q().conn, run: () => q().connect() });
  def('query.disconnect', 'Desconectar', { icon: 'disconnect', enabled: connected, run: () => q().disconnect() });
  def('query.disconnectAll', 'Desconectar Todas as Consultas', { enabled: () => studio.queryDocs().some((x) => x.conn), run: async () => { for (const x of studio.queryDocs()) if (x.conn) await x.disconnect(); } });
  def('query.changeConnection', 'Alterar Conexão...', { icon: 'connect', enabled: idle, run: () => q().changeConnection() });
  def('query.execute', 'Executar', { icon: 'execute', keys: ['F5', 'Ctrl+E'], title: 'Executar (F5)', enabled: () => !!q() && !q().isExecuting(), run: () => q().execute() });
  def('query.parse', 'Analisar', { icon: 'parse', keys: ['Ctrl+F5'], title: 'Analisar (Ctrl+F5)', enabled: idle, run: () => q().parse() });
  def('query.cancel', 'Cancelar Execução da Consulta', { icon: 'stop', keys: ['Alt+Break', 'Alt+Pause'], title: 'Cancelar Execução da Consulta (Alt+Break)', enabled: () => !!q()?.isExecuting(), run: () => q().cancel() });
  def('query.estimatedPlan', 'Exibir Plano de Execução Estimado', { icon: 'plan', keys: ['Ctrl+L'], title: 'Exibir Plano de Execução Estimado (Ctrl+L)', enabled: connected, run: () => q().estimatedPlan() });
  def('query.actualPlan', 'Incluir Plano de Execução Real', { icon: 'plan', keys: ['Ctrl+M'], title: 'Incluir Plano de Execução Real (Ctrl+M)', enabled: hasQ, checked: () => !!q()?.actualPlan, run: () => q().toggleActualPlan() });
  def('query.clientStats', 'Incluir Estatísticas do Cliente', { icon: 'stats', keys: ['Shift+Alt+S'], title: 'Incluir Estatísticas do Cliente (Shift+Alt+S)', enabled: hasQ, checked: () => !!q()?.clientStats, run: () => q().toggleClientStats() });
  def('query.design', 'Design Query in Editor...', { icon: 'diagram', keys: ['Ctrl+Shift+Q'], title: 'Design Query in Editor (Ctrl+Shift+Q)', enabled: () => connected() && !!curServer(),
    run: async () => {
      const qd = q(), e = qd.editor;
      const sql = await studio.invoke('./designer.js', 'queryDesigner', qd.server, qd.db, e.getSelectionText() || '');
      if (typeof sql === 'string') { if (e.getSelectionText()) e.replaceSelection(sql); else e.insertText(sql); e.focus(); }
    } });
  def('query.templateParams', 'Especificar Valores para Parâmetros de Modelo...', { icon: 'param', keys: ['Ctrl+Shift+M'], enabled: hasQ, run: () => studio.invoke('./templates.js', 'specifyTemplateParameters', q()) });
  def('query.resGrid', 'Resultados em Grade', { icon: 'grid', keys: ['Ctrl+D'], title: 'Resultados em Grade (Ctrl+D)', enabled: hasQ, checked: () => q()?.resultsMode === 'grid', run: () => q().setResultsMode('grid') });
  def('query.resText', 'Resultados em Texto', { icon: 'text', keys: ['Ctrl+T'], title: 'Resultados em Texto (Ctrl+T)', enabled: hasQ, checked: () => q()?.resultsMode === 'text', run: () => q().setResultsMode('text') });
  def('query.resFile', 'Resultados em Arquivo', { icon: 'file', keys: ['Ctrl+Shift+F'], title: 'Resultados em Arquivo (Ctrl+Shift+F)', enabled: hasQ, checked: () => q()?.resultsMode === 'file', run: () => q().setResultsMode('file') });
  def('query.sqlcmd', 'Modo SQLCMD', { enabled: hasQ, checked: () => !!q()?.sqlcmdMode, run: () => q().toggleSqlcmdMode() });
  def('query.options', 'Opções de Consulta...', { icon: 'properties', title: 'Opções de Consulta', enabled: hasQ, run: () => q().queryOptions() });
  def('query.resultsPane', 'Mostrar Painel de Resultados', { icon: 'results', keys: ['Ctrl+R'], enabled: hasQ, run: () => q().toggleResultsPane() });
  def('query.switchPane', 'Alternar entre Editor e Resultados', { keys: ['F6'], enabled: hasQ, run: () => { const t = document.activeElement; if (t?.closest?.('.ed-root')) q().showTab('results'); else q().editor.focus(); } });
  def('query.saveResults', 'Salvar Resultados Como...', { enabled: hasQ, run: () => q().saveResults?.() });
  def('query.database', 'Selecionar Banco de Dados', { keys: ['Ctrl+U'], enabled: connected, run: () => S.toolbars?.focusDb() });
  def('query.ownText', 'Executar Instrução Atual', { enabled: hasQ, display: 'F5 (seleção)', run: () => q().execute() });

  // atalhos de consulta configuráveis (Alt+F1, Ctrl+F1, Ctrl+1..0)
  const sc = studio.settings.general.queryShortcuts || {};
  for (const key of Object.keys(sc)) def('qshortcut.' + key, `Atalho ${key}`, { keys: [key], run: () => runShortcut(key), hidden: true });

  // ---- Projeto ----
  def('project.newConnection', 'Adicionar Nova Conexão...', { icon: 'connect', run: () => { S.dock.show('solution'); studio.invoke('./solution.js', 'addConnection'); } });
  def('project.newQuery', 'Nova Consulta no Projeto', { icon: 'newQuery', run: () => { S.dock.show('solution'); studio.invoke('./solution.js', 'newQueryInProject'); } });
  def('project.show', 'Exibir Gerenciador de Soluções', { icon: 'folder', run: () => S.dock.show('solution') });

  // ---- Ferramentas ----
  def('tools.profiler', 'SQL Server Profiler', { icon: 'activity', enabled: () => !!curServer(), run: () => studio.invoke('./admin/server.js', 'xeventProfiler', curServer()) });
  def('tools.xevent', 'Profiler de Eventos Estendidos (XEvent)', { icon: 'activity', enabled: () => !!curServer(), run: () => studio.invoke('./admin/server.js', 'xeventProfiler', curServer()) });
  def('tools.activity', 'Monitor de Atividades', { icon: 'monitor', keys: ['Ctrl+Alt+A'], title: 'Monitor de Atividades (Ctrl+Alt+A)', enabled: () => !!curServer(), run: () => studio.invoke('./admin/server.js', 'activityMonitor', curServer()) });
  def('tools.errorLog', 'Visualizador de Arquivos de Log...', { icon: 'log', enabled: () => !!curServer(), run: () => studio.invoke('./admin/server.js', 'errorLogViewer', curServer()) });
  def('tools.generateScripts', 'Gerar Scripts...', { icon: 'script', enabled: () => !!curServer(), run: () => studio.invoke('./scripting.js', 'generateScriptsWizard', curServer(), curDb()) });
  def('tools.registerServer', 'Registrar Servidor...', { icon: 'registered', run: () => { S.dock.show('registered'); studio.invoke('./registered.js', 'newRegistration'); } });
  def('tools.options', 'Opções...', { icon: 'properties', run: () => studio.invoke('./options.js', 'showOptions') });
  def('tools.customize', 'Personalizar...', { enabled: () => false, run: () => {} });

  // ---- Janela ----
  def('window.new', 'Nova Janela', { icon: 'newQuery', run: () => { const d = studio.activeDocument; return d ? studio.newQueryLike(d) : openQuery({}); } });
  def('window.splitH', 'Dividir Horizontalmente', { enabled: () => docApi.all().length > 1, run: () => docApi.splitGroup(docApi.raw(studio.activeDocument), 'h') });
  def('window.splitV', 'Dividir Verticalmente', { enabled: () => docApi.all().length > 1, run: () => docApi.splitGroup(docApi.raw(studio.activeDocument), 'v') });
  def('window.moveMain', 'Mover para o Grupo Principal', { enabled: () => docApi.all().length > 1, run: () => docApi.moveToMain(docApi.raw(studio.activeDocument)) });
  def('window.closeAll', 'Fechar Todos os Documentos', { enabled: () => docApi.all().length > 0, run: () => docApi.closeAll() });
  def('window.reset', 'Redefinir Layout da Janela', { run: () => S.dock.reset() });
  def('window.next', 'Próxima Janela', { keys: ['Ctrl+Tab', 'Ctrl+F6'], enabled: () => docApi.all().length > 1, run: () => docApi.cycleMru() });
  def('window.prev', 'Janela Anterior', { keys: ['Ctrl+Shift+Tab', 'Ctrl+Shift+F6'], enabled: () => docApi.all().length > 1, run: () => docApi.cycle(-1) });

  // ---- Ajuda ----
  def('help.about', 'Sobre o cas Management Studio', { icon: 'info', run: about });
  def('help.shortcuts', 'Atalhos de Teclado', { icon: 'info', keys: ['F1'], run: shortcutsHelp });
}

function about() {
  const s = S.info || {};
  const srv = studio.servers.map((x) => `${x.name} — ${x.version || 'casSQL ' + (x.product_version || '')} (${x.edition || ''})`);
  const rows = [
    ['cas Management Studio', s.version || ''],
    ['Sistema operacional', [s.os, s.arch].filter(Boolean).join(' / ')],
    ['Computador', s.hostname || ''],
    ['Pasta de configuração', s.config_dir || ''],
    ['Navegador', navigator.userAgent],
    ...(srv.length ? srv.map((x, i) => [i ? '' : 'Servidores conectados', x]) : [['Servidores conectados', '(nenhum)']]),
  ];
  showDialog({
    title: 'Sobre o cas Management Studio', width: 560, resizable: false,
    content: h('div', { class: 'about' },
      h('div', { class: 'about-head' }, h('img', { src: 'favicon.svg', width: 56, height: 56, alt: '' }),
        h('div', null, h('div', { class: 'about-title' }, 'cas Management Studio'), h('div', { class: 'hint' }, 'Ferramenta gráfica de administração e consultas do casSQL'))),
      h('table', { class: 'about-table' }, rows.map(([k, v]) => h('tr', null, h('th', null, k), h('td', null, v)))),
      h('div', { class: 'hint' }, 'Componentes: cliente TDS 7.4/8.0, editor T-SQL, Pesquisador de Objetos, plano de execução, scripts, administração.')),
    buttons: [{ text: 'OK', primary: true }],
  });
}

function shortcutsHelp() {
  const rows = [['Nova consulta', 'Ctrl+N'], ['Abrir arquivo', 'Ctrl+O'], ['Salvar', 'Ctrl+S'], ['Executar', 'F5 / Ctrl+E'], ['Analisar', 'Ctrl+F5'],
    ['Cancelar execução', 'Alt+Break'], ['Plano estimado', 'Ctrl+L'], ['Plano real', 'Ctrl+M'], ['Resultados em grade/texto/arquivo', 'Ctrl+D / Ctrl+T / Ctrl+Shift+F'],
    ['Painel de resultados', 'Ctrl+R'], ['Pesquisador de Objetos', 'F8'], ['Propriedades', 'F4'], ['Detalhes', 'F7'], ['Trocar banco de dados', 'Ctrl+U'],
    ['Comentar / Remover comentário', 'Ctrl+K Ctrl+C / Ctrl+K Ctrl+U'], ['Próxima janela', 'Ctrl+Tab']];
  showDialog({ title: 'Atalhos de Teclado', width: 520, resizable: false,
    content: h('table', { class: 'about-table' }, rows.map(([k, v]) => h('tr', null, h('th', null, k), h('td', null, v)))), buttons: [{ text: 'OK', primary: true }] });
}

export { icon, errText, ed };

