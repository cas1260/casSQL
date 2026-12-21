// Definição dos painéis: Pesquisador de Objetos, Servidores Registrados, Soluções, Modelos, Propriedades, Lista de Erros, Saída.
import { studio } from '../studio.js';
import { h, icon, clear, propertyGrid, simpleTable, errText, toast, toolbar } from '../ui.js';
import { activeQuery } from './queries.js';
import { formatServerName } from './pure.js';
import { S } from './state.js';

const PROPS_SEL = 'sel', PROPS_DOC = 'doc';

/** Monta um módulo de outro agente em `container`. Falha → mensagem no próprio painel (não lança). */
async function mountVia(container, path, fn) {
  try {
    const mod = await import(new URL(path, new URL('../', import.meta.url)).href);
    if (typeof mod[fn] !== 'function') throw new Error(`${path.replace(/^\.\//, '')} não exporta ${fn}`);
    await mod[fn](container);
  } catch (e) {
    console.warn(path, e);
    clear(container);
    container.append(h('div', { class: 'dock-error' }, icon('warning'), h('span', null, `Recurso indisponível: ${errText(e)}`)));
  }
}

function mountExplorer(container) {
  return import('../explorer.js').then(({ ObjectExplorer }) => {
    studio.explorer = new ObjectExplorer(container);
    for (const s of studio.servers) studio.explorer.addServer(s);
  });
}

// ---- Propriedades ----------------------------------------------------------------------------
function mountProperties(container) {
  let mode = activeQuery() ? PROPS_DOC : PROPS_SEL, token = 0;
  const host = h('div', { class: 'props-host' });
  container.append(host);

  async function render() {
    const my = ++token;
    const show = (node) => { if (my === token) host.replaceChildren(node); };
    if (mode === PROPS_DOC) {
      const q = activeQuery();
      if (q) return show(propertyGrid(queryProps(q), { description: false }));
      mode = PROPS_SEL;
    }
    const sel = studio.explorer?.getSelection?.();
    if (!sel) return show(h('div', { class: 'dock-empty' }, 'Selecione um objeto no Pesquisador de Objetos ou uma janela de consulta.'));
    try {
      const mod = await import('../explorer.js');
      const items = await mod.nodeProperties(sel);
      show(propertyGrid(items || []));
    } catch (e) { show(h('div', { class: 'dock-error' }, icon('error'), h('span', null, errText(e)))); }
  }

  studio.on('selection-changed', () => { mode = PROPS_SEL; render(); });
  studio.on('document-activated', (d) => { mode = d && activeQuery() ? PROPS_DOC : PROPS_SEL; render(); });
  studio.on('query-status', (s) => { if (mode === PROPS_DOC && s.doc === studio.activeDocument) render(); });
  render();
}

function queryProps(q) {
  const s = q.server || {};
  const state = { connected: 'Conectado', running: 'Executando', done: 'Concluído', error: 'Concluído com erros', cancelled: 'Cancelado', disconnected: 'Desconectado' };
  const st = S.lastStatus.get(studio.activeDocument) || {};
  return [
    { category: 'Geral', name: 'Nome do arquivo', value: q.path ? q.path.split(/[\\/]/).pop() : studio.activeDocument?.title?.split(' - ')[0] },
    { category: 'Geral', name: 'Caminho completo', value: q.path || '(não salvo)' },
    { category: 'Geral', name: 'Alterado', value: q.dirty ? 'Sim' : 'Não' },
    { category: 'Conexão', name: 'Servidor', value: s.name ? formatServerName(s.host, s.port) : '(desconectado)' },
    { category: 'Conexão', name: 'Versão do servidor', value: s.product_version || s.version },
    { category: 'Conexão', name: 'Logon', value: s.login },
    { category: 'Conexão', name: 'SPID', value: q.spid },
    { category: 'Conexão', name: 'Banco de dados', value: q.db },
    { category: 'Conexão', name: 'Criptografia', value: s.encrypt === 'strict' ? 'Strict (TDS 8.0)' : 'Opcional' },
    { category: 'Execução', name: 'Estado', value: state[st.state] || (q.conn ? 'Conectado' : 'Desconectado') },
    { category: 'Execução', name: 'Tempo decorrido', value: st.elapsed != null ? `${(st.elapsed / 1000).toFixed(2)} s` : '' },
    { category: 'Execução', name: 'Linhas retornadas', value: st.rows },
    { category: 'Execução', name: 'Transação aberta', value: q.inTransaction ? 'Sim' : 'Não' },
    { category: 'Execução', name: 'Resultados para', value: { grid: 'Grade', text: 'Texto', file: 'Arquivo' }[q.resultsMode] },
    { category: 'Execução', name: 'Modo SQLCMD', value: q.sqlcmdMode ? 'Ativado' : 'Desativado' },
  ];
}

// ---- Lista de Erros ---------------------------------------------------------------------------
let errorRows = [];
let errorTable;
let errorBadge = () => {};

function renderErrors() {
  errorTable?.setRows(errorRows);
  errorBadge(errorRows.length);
}

function mountErrors(container) {
  errorTable = simpleTable([
    { title: '', width: 28, render: () => icon('error') },
    { title: 'Descrição', render: (r) => h('span', { title: r.text }, r.text.split('\n').join(' — ')) },
    { title: 'Arquivo', width: 220, render: (r) => r.docTitle },
    { title: 'Linha', width: 60, class: 'num', render: (r) => (r.line > 0 ? r.line : '') },
  ], errorRows, {
    onDblClick: (r) => goToError(r),
  });
  errorTable.classList.add('errlist');
  const bar = toolbar([{ icon: 'delete', text: 'Limpar', title: 'Limpar a Lista de Erros', onClick: () => { errorRows = []; renderErrors(); } }]);
  container.append(bar, errorTable);
  renderErrors();
}

function goToError(r) {
  const d = r.doc;
  if (!d || d.closed) return;
  d.focus?.();
  const ed = r.query?.editor;
  if (!ed || !(r.line > 0)) return;
  if (typeof ed.selectLine === 'function') ed.selectLine(r.line); else ed.goToLine?.(r.line);
  ed.focus?.();
}

function onErrors(list) {
  const docs = new Set((list || []).map((e) => e.doc).filter(Boolean));
  if (!docs.size) docs.add(studio.activeDocument);
  errorRows = errorRows.filter((r) => !docs.has(r.doc));
  for (const e of list || []) {
    errorRows.push({ text: String(e.text || ''), line: Number(e.line) || 0, doc: e.doc, query: e.query, docTitle: String(e.doc?.title || '').replace(/\*$/, '') });
  }
  renderErrors();
}

// ---- Saída -------------------------------------------------------------------------------------
const outputLines = [];
let outputEl;
const stamp = () => new Date().toLocaleTimeString('pt-BR');

function pushOutput(text) {
  outputLines.push(`[${stamp()}] ${text}`);
  if (outputLines.length > 2000) outputLines.shift();
  if (outputEl) {
    outputEl.append(h('div', { class: 'out-line' }, outputLines.at(-1)));
    while (outputEl.childNodes.length > 2000) outputEl.firstChild.remove();
    outputEl.scrollTop = outputEl.scrollHeight;
  }
}

function mountOutput(container) {
  outputEl = h('div', { class: 'output-log', tabIndex: 0 }, outputLines.map((l) => h('div', { class: 'out-line' }, l)));
  const bar = toolbar([{ icon: 'delete', text: 'Limpar', title: 'Limpar a Saída', onClick: () => { outputLines.length = 0; clear(outputEl); } }]);
  container.append(bar, outputEl);
  outputEl.scrollTop = outputEl.scrollHeight;
}

export function panelDefs() {
  studio.on('errors', onErrors);
  studio.on('output', (t) => pushOutput(String(t)));
  return [
    { id: 'explorer', title: 'Pesquisador de Objetos', side: 'left', icon: 'explorer', visible: true, mount: mountExplorer },
    { id: 'registered', title: 'Servidores Registrados', side: 'left', icon: 'registered', mount: (c) => mountVia(c, './registered.js', 'mountRegisteredServers') },
    { id: 'solution', title: 'Gerenciador de Soluções', side: 'left', icon: 'folder', mount: (c) => mountVia(c, './solution.js', 'mountSolutionExplorer') },
    { id: 'templates', title: 'Navegador de Modelos', side: 'left', icon: 'template', mount: (c) => mountVia(c, './templates.js', 'mountTemplateBrowser') },
    { id: 'properties', title: 'Propriedades', side: 'right', icon: 'properties', mount: mountProperties },
    { id: 'errors', title: 'Lista de Erros', side: 'bottom', icon: 'error', mount: mountErrors },
    { id: 'output', title: 'Saída', side: 'bottom', icon: 'log', mount: mountOutput },
  ];
}

export { mountVia };

