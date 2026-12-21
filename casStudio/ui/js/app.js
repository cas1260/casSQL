// Casca do casStudio: monta o singleton `studio` (contrato em studio.js e README) e a janela principal.
// Dono: agente SHELL. Partes em js/shell/ (puro.js = funções testáveis em Node).
//
// Eventos do barramento (studio.on / studio.emit) além dos do README:
//   'query-status' {doc, query, text, state, server, login, db, spid, elapsed, rows}   (QUERY → casca; state: connected|running|
//                   done|error|cancelled|disconnected). Atualiza a barra de status, a barra Editor SQL e a janela Propriedades.
//   'query-cursor' {doc, query, line, col, sel, ch?}   posição do cursor → "Lin/Col/Car" da barra de status.
//   'errors' [{text, line, doc, query}]                Lista de Erros (substitui os erros do documento; [] limpa).
//   'output' texto                                     painel Saída.
//   'status-message' {text, kind}                      (casca) mensagem avulsa da barra de status (studio.status).
//   'document-closed' Document                         (casca) depois de fechar uma aba.
//   'recent-changed'                                   (casca) lista de arquivos recentes mudou.
import { studio } from './studio.js';
import { api } from './api.js';
import { h, icon, toast, showError, confirmBox, errText } from './ui.js';
import { installCore } from './shell/core.js';
import { installConnection } from './shell/connect.js';
import { fileApi } from './shell/files.js';
import { createDock } from './shell/dock.js';
import { docApi } from './shell/docs.js';
import { panelDefs } from './shell/panels.js';
import { installQueries, openQuery, openFile, openFilesWithServer, saveDrafts, armAutoRecover, recoverDrafts, queryDocs } from './shell/queries.js';
import { registerCommands } from './shell/commands.js';
import { registerCommands2 } from './shell/commands2.js';
import { buildMenubar, refreshReports } from './shell/menus.js';
import { buildToolbars } from './shell/toolbars.js';
import { buildStatusbar } from './shell/statusbar.js';
import { installKeys, rebuildKeys } from './shell/keys.js';
import { run } from './shell/registry.js';
import { S } from './shell/state.js';
import { DEFAULT_SETTINGS } from './shell/pure.js';

export { DEFAULT_SETTINGS };

installCore();
installConnection();
Object.assign(studio, fileApi, {
  openDocuments: () => docApi.all(),
  showPanel: (id) => S.dock?.show(id),
});

// disconnectServer: conexão ainda usada por uma janela de consulta fica viva (as consultas reconectam com `like`)
const baseDisconnect = studio.disconnectServer;
studio.disconnectServer = async (server) => {
  if (queryDocs().some((q) => q.server === server)) {
    const i = studio.servers.indexOf(server);
    if (i >= 0) studio.servers.splice(i, 1);
    (studio._detached ||= new Set()).add(server);
    try { studio.explorer?.removeServer(server); } catch (e) { console.error(e); }
    studio.emit('server-disconnected', server);
    studio.emit('output', `Desconectado de ${server.name} no Pesquisador de Objetos (janelas de consulta abertas mantêm a conexão).`);
    return;
  }
  return baseDisconnect(server);
};

function welcome() {
  const el = document.getElementById('welcome');
  el.append(
    h('img', { src: 'favicon.svg', alt: '' }),
    h('h1', null, 'cas Management Studio'),
    h('div', null, 'Administração e consultas do casSQL'),
    h('div', { class: 'wl-actions' },
      h('button', { class: 'btn primary', onclick: () => studio.connectDialog() }, icon('connect'), ' Conectar...'),
      h('button', { class: 'btn', onclick: () => run('file.newQuery') }, icon('newQuery'), ' Nova Consulta'),
      h('button', { class: 'btn', onclick: () => openFile() }, icon('open'), ' Abrir Arquivo...')),
    h('div', { class: 'wl-keys' },
      ...[['Nova Consulta', 'Ctrl+N'], ['Executar', 'F5'], ['Pesquisador de Objetos', 'F8'], ['Propriedades', 'F4'], ['Abrir arquivo', 'Ctrl+O']]
        .flatMap(([a, k]) => [h('span', null, a), h('kbd', null, k)])));
}

/** Arquivos .sql soltos na janela abrem como consulta. */
function dropFiles() {
  const body = document.getElementById('dock-center');
  body.addEventListener('dragover', (e) => { if ([...(e.dataTransfer?.types || [])].includes('Files')) e.preventDefault(); });
  body.addEventListener('drop', async (e) => {
    const files = [...(e.dataTransfer?.files || [])];
    if (!files.length) return;
    e.preventDefault();
    for (const f of files) {
      if (f.size > 64 * 1024 * 1024) { toast(`${f.name} é grande demais (máx. 64 MiB).`, 'warning'); continue; }
      try { await openQuery({ text: await f.text(), title: f.name }); } catch (err) { showError(err); }
    }
  });
}

/** Arquivos enviados por outra instância (casstudio arquivo.sql com a janela já aberta). */
function pollPending() {
  let busy = false;
  window.addEventListener('focus', async () => {
    if (busy) return;
    busy = true;
    try {
      const info = await api.startup();
      if (info.files?.length) await openFilesWithServer(info.files);
    } catch { /* sem serviço */ } finally { busy = false; }
  });
}

async function startup(info) {
  const mode = studio.settings.general.startup;
  const files = info.files || [];
  let server = null;
  if (info.connect) server = await studio.connectDialog({ ...info.connect, attach: true });
  else if (mode !== 'empty' && !files.length) server = await studio.connectDialog({ attach: true });
  if (files.length) await openFilesWithServer(files);
  else if (server && mode === 'explorer-query') await openQuery({ server, db: info.connect?.database || undefined });
  await recoverDrafts();
}

async function main() {
  try { await studio.loadSettings(); } catch (e) { console.error(e); }
  let info = {};
  try { info = await api.startup(); } catch (e) { showError(e, 'O serviço local do casStudio não está respondendo'); }
  S.info = info;
  studio.activeDocument = null;

  registerCommands();
  registerCommands2();
  S.dock = createDock(panelDefs(), { onResize: () => window.dispatchEvent(new Event('resize')) });
  buildMenubar();
  buildToolbars();
  buildStatusbar();
  installQueries();
  installKeys();
  welcome();
  dropFiles();
  pollPending();
  studio.on('selection-changed', () => S.toolbars?.refresh());
  for (const ev of ['document-activated', 'server-connected', 'server-disconnected', 'selection-changed']) studio.on(ev, () => setTimeout(refreshReports, 50));
  studio.applyTheme();
  armAutoRecover();
  document.title = 'cas Management Studio';

  window.addEventListener('beforeunload', (e) => {
    saveDrafts();
    if (docApi.hasDirty()) { e.preventDefault(); e.returnValue = ''; }
  });
  window.addEventListener('unhandledrejection', (e) => { console.error(e.reason); toast(errText(e.reason), 'error'); });

  // F1 não deve abrir a ajuda do navegador; Ctrl+S/Ctrl+P/F5 não devem agir no navegador
  document.addEventListener('contextmenu', (e) => { if (!e.target.closest('input, textarea, .ed-root, .doctab, .oe-tree, .rs-tree, .qg-root, .stable-wrap, [data-ctx]')) e.preventDefault(); });

  // Ctrl+N/Ctrl+T/Ctrl+W são reservados do navegador; a trava de teclado só vale em tela inteira/PWA, então a falha é esperada.
  try { navigator.keyboard?.lock?.(['KeyN', 'KeyT', 'KeyW']).catch(() => {}); } catch { /* sem suporte */ }

  window.studio = studio; // depuração
  try { await startup(info); } catch (e) { showError(e); }
}

main().catch((e) => { console.error(e); document.body.prepend(h('pre', { style: 'color:#c00;padding:12px;white-space:pre-wrap' }, 'Falha ao iniciar: ' + errText(e))); });

