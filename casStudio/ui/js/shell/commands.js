// Comandos: Arquivo, Editar, Exibir. (Consulta, Ferramentas, Janela e Ajuda ficam em commands2.js.)
import { studio } from '../studio.js';
import { toast, confirmBox, showError, errText } from '../ui.js';
import { api } from '../api.js';
import { def, run } from './registry.js';
import { S } from './state.js';
import { docApi } from './docs.js';
import { activeQuery, openQuery, openFile, openPath, saveAll, saveDrafts, explorerSelection } from './queries.js';
import { edit, findInFiles, ed } from './editcmds.js';
import { basename } from './pure.js';

export const hasQ = () => !!activeQuery();
export const hasDoc = () => !!studio.activeDocument;
/** Servidor "atual": da consulta ativa, senão do Pesquisador, senão o único conectado. */
export function curServer() {
  const q = activeQuery();
  if (q?.server) return q.server;
  const sel = explorerSelection();
  if (sel?.server) return sel.server;
  return studio.servers.length === 1 ? studio.servers[0] : null;
}
export function curDb() { const q = activeQuery(); return q?.db || explorerSelection()?.db || undefined; }
export const panel = (id) => S.dock.toggle(id);
const panelOn = (id) => () => S.dock.isVisible(id);

async function quit() {
  if (docApi.hasDirty()) {
    const r = await confirmBox('Há documentos com alterações não salvas.\nDeseja sair mesmo assim?', 'cas Management Studio', ['Sim', 'Não']);
    if (r !== 'Sim') return;
  }
  if (!(await docApi.closeAll())) return;
  saveDrafts();
  try { await api.quit(); } catch { /* o processo já pode ter encerrado */ }
  window.close();
  document.body.replaceChildren(Object.assign(document.createElement('div'), { style: 'padding:40px;font:14px sans-serif', textContent: 'O cas Management Studio foi encerrado. Você pode fechar esta janela.' }));
}

async function disconnectExplorer() {
  const sel = explorerSelection();
  const s = sel?.server || (studio.servers.length === 1 ? studio.servers[0] : null);
  if (!s) return;
  await studio.disconnectServer(s);
}

export function registerCommands() {
  // ---- Arquivo ----
  def('file.newQuery', 'Nova Consulta', { icon: 'newQuery', keys: ['Ctrl+N'], title: 'Nova Consulta (Ctrl+N)', run: () => openQuery({}) });
  def('file.newQueryCurrent', 'Consulta com a Conexão Atual', { icon: 'newQuery', display: 'Ctrl+N', enabled: () => !!curServer(),
    run: () => { const s = curServer(); return openQuery({ server: s, db: curDb() }); } });
  def('file.newQueryEngine', 'Consulta do Mecanismo de Banco de Dados', { icon: 'newQuery', run: async () => { const s = await studio.connectDialog({ attach: false }); if (s) await openQuery({ server: s }); } });
  def('file.newProject', 'Projeto...', { icon: 'folder', run: () => { S.dock.show('solution'); toast('Use "Nova Solução" na barra do Gerenciador de Soluções.', 'info', 5000); } });
  def('file.newFile', 'Arquivo...', { icon: 'file', run: () => openQuery({ server: null, title: `SQLQuery${Date.now() % 1000}.sql` }) });
  def('file.open', 'Arquivo...', { icon: 'open', keys: ['Ctrl+O'], title: 'Abrir Arquivo (Ctrl+O)', run: openFile });
  def('file.openSolution', 'Projeto/Solução...', { icon: 'folder', keys: ['Ctrl+Shift+O'], run: () => { S.dock.show('solution'); toast('Use "Abrir Solução" na barra do Gerenciador de Soluções.', 'info', 5000); } });
  def('file.close', 'Fechar', { keys: ['Ctrl+F4'], enabled: hasDoc, run: () => docApi.close(docApi.raw(studio.activeDocument)) });
  def('file.closeSolution', 'Fechar Solução', { enabled: () => !!studio.settings.tools?.lastSolution, run: () => studio.invoke('./solution.js', 'closeSolution') });
  def('file.save', () => `Salvar ${studio.activeDocument ? studio.activeDocument.title.replace(/\*$/, '').split(' - ')[0] : ''}`.trim(), { icon: 'save', keys: ['Ctrl+S'], title: 'Salvar (Ctrl+S)', enabled: hasQ, run: () => activeQuery().save() });
  def('file.saveAs', () => `Salvar ${studio.activeDocument ? studio.activeDocument.title.replace(/\*$/, '').split(' - ')[0] : ''} Como...`.trim(), { keys: [], enabled: hasQ, run: () => activeQuery().saveAs() });
  def('file.saveAll', 'Salvar Tudo', { icon: 'saveAll', keys: ['Ctrl+Shift+S'], title: 'Salvar Tudo (Ctrl+Shift+S)', enabled: () => studio.queryDocs().length > 0, run: saveAll });
  def('file.pageSetup', 'Configurar Página...', { icon: 'print', enabled: hasDoc, run: () => window.print() });
  def('file.print', 'Imprimir...', { icon: 'print', keys: ['Ctrl+P'], enabled: hasDoc, run: () => window.print() });
  def('file.connectExplorer', 'Conectar Pesquisador de Objetos...', { icon: 'connect', run: () => studio.connectDialog() });
  def('file.disconnectExplorer', 'Desconectar Pesquisador de Objetos', { icon: 'disconnect', enabled: () => studio.servers.length > 0, run: disconnectExplorer });
  def('file.exit', 'Sair', { icon: 'exit', display: 'Alt+F4', run: quit });

  // ---- Editar (o editor trata os atalhos; a casca encaminha quando o menu é usado) ----
  def('edit.undo', 'Desfazer', { icon: 'undo', display: 'Ctrl+Z', title: 'Desfazer (Ctrl+Z)', enabled: hasQ, run: edit.undo });
  def('edit.redo', 'Refazer', { icon: 'redo', display: 'Ctrl+Y', title: 'Refazer (Ctrl+Y)', enabled: hasQ, run: edit.redo });
  def('edit.cut', 'Recortar', { icon: 'cut', display: 'Ctrl+X', run: () => edit.copy(true) });
  def('edit.copy', 'Copiar', { icon: 'copy', display: 'Ctrl+C', run: () => edit.copy(false) });
  def('edit.paste', 'Colar', { icon: 'paste', display: 'Ctrl+V', run: edit.paste });
  def('edit.delete', 'Excluir', { icon: 'delete', display: 'Del', enabled: hasQ, run: edit.delete });
  def('edit.selectAll', 'Selecionar Tudo', { display: 'Ctrl+A', run: edit.selectAll });
  def('edit.find', 'Localização Rápida', { icon: 'find', display: 'Ctrl+F', enabled: hasQ, run: () => { ed().find(); } });
  def('edit.replace', 'Substituição Rápida', { display: 'Ctrl+H', enabled: hasQ, run: () => { ed().replace(); } });
  def('edit.findNext', 'Localizar Próximo', { display: 'F3', enabled: hasQ, run: () => { ed().findNext(); } });
  def('edit.findInFiles', 'Localizar nos Arquivos...', { run: findInFiles });
  def('edit.goToLine', 'Ir Para Linha...', { display: 'Ctrl+G', enabled: hasQ, run: edit.goToLine });
  def('edit.format', 'Formatar Seleção', { enabled: hasQ, run: edit.formatSelection });
  def('edit.upper', 'Colocar em Maiúsculas', { display: 'Ctrl+Shift+U', enabled: hasQ, run: () => ed().toUpperCase() });
  def('edit.lower', 'Colocar em Minúsculas', { display: 'Ctrl+Shift+L', enabled: hasQ, run: () => ed().toLowerCase() });
  def('edit.comment', 'Comentar a Seleção', { icon: 'comment', display: 'Ctrl+K, Ctrl+C', title: 'Comentar a seleção', enabled: hasQ, run: () => ed().commentSelection() });
  def('edit.uncomment', 'Remover Comentário da Seleção', { icon: 'uncomment', display: 'Ctrl+K, Ctrl+U', title: 'Remover comentário da seleção', enabled: hasQ, run: () => ed().uncommentSelection() });
  def('edit.indent', 'Aumentar Recuo', { icon: 'indent', display: 'Tab', title: 'Aumentar recuo', enabled: hasQ, run: () => ed().indentSelection() });
  def('edit.outdent', 'Diminuir Recuo', { icon: 'outdent', display: 'Shift+Tab', title: 'Diminuir recuo', enabled: hasQ, run: () => ed().outdentSelection() });
  def('edit.listMembers', 'Listar Membros', { display: 'Ctrl+J', enabled: hasQ, run: () => ed().listMembers() });
  def('edit.paramInfo', 'Informações de Parâmetro', { icon: 'param', display: 'Ctrl+Shift+Espaço', enabled: hasQ, run: () => ed().parameterInfo() });
  def('edit.refreshIntellisense', 'Atualizar Cache Local do IntelliSense', { display: 'Ctrl+Shift+R', enabled: hasQ, run: edit.refreshIntellisense });
  def('edit.intellisenseToggle', 'Habilitar IntelliSense', { icon: 'intellisense', title: 'Habilitar/Desabilitar IntelliSense',
    checked: () => studio.settings.editor?.intellisense !== false,
    run: () => { studio.settings.editor.intellisense = !(studio.settings.editor.intellisense !== false); return studio.applySettings(studio.settings); } });

  // ---- Exibir ----
  const view = (id, text, ic, key, extra = {}) => def('view.' + id, text, { icon: ic, keys: key ? [key] : [], checked: panelOn(id), run: () => panel(id), ...extra });
  view('explorer', 'Pesquisador de Objetos', 'explorer', 'F8', { title: 'Pesquisador de Objetos (F8)' });
  def('view.details', 'Detalhes do Pesquisador de Objetos', { icon: 'properties', keys: ['F7'], run: () => studio.invoke('./details.js', 'openDetails', explorerSelection() || undefined) });
  view('registered', 'Servidores Registrados', 'registered', 'Ctrl+Alt+G', { title: 'Servidores Registrados (Ctrl+Alt+G)' });
  view('solution', 'Gerenciador de Soluções', 'folder', 'Ctrl+Alt+L', { title: 'Gerenciador de Soluções (Ctrl+Alt+L)' });
  view('templates', 'Navegador de Modelos', 'template', 'Ctrl+Alt+T', { title: 'Navegador de Modelos (Ctrl+Alt+T)' });
  view('properties', 'Janela Propriedades', 'properties', 'F4', { title: 'Janela Propriedades (F4)' });
  view('errors', 'Lista de Erros', 'error', 'Ctrl+\\ Ctrl+E');
  view('output', 'Saída', 'log', 'Ctrl+Alt+O');
  def('view.tbStandard', 'Padrão', { checked: () => studio.settings.general.toolbars?.standard !== false, run: () => toggleToolbar('standard') });
  def('view.tbSql', 'Editor SQL', { checked: () => studio.settings.general.toolbars?.sqlEditor !== false, run: () => toggleToolbar('sqlEditor') });
  def('view.statusBar', 'Barra de Status', { checked: () => studio.settings.general.showStatusBar !== false, run: () => { studio.settings.general.showStatusBar = !(studio.settings.general.showStatusBar !== false); return studio.applySettings(studio.settings); } });
  def('view.fullscreen', 'Tela Inteira', { icon: 'fullscreen', keys: ['Shift+Alt+Enter'], checked: () => !!document.fullscreenElement,
    run: async () => { try { if (document.fullscreenElement) await document.exitFullscreen(); else await document.documentElement.requestFullscreen(); } catch (e) { toast('Tela inteira indisponível: ' + errText(e), 'warning'); } } });
}

function toggleToolbar(k) {
  const t = (studio.settings.general.toolbars ||= { standard: true, sqlEditor: true });
  t[k] = t[k] === false;
  S.toolbars?.refresh();
  return studio.saveSettings();
}

export { run, basename, showError, openPath };


