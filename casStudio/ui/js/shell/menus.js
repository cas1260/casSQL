// Barra de menus no estilo SSMS (rótulos pt-BR).
import { studio } from '../studio.js';
import { h, contextMenu, closeMenus } from '../ui.js';
import { item } from './registry.js';
import { S } from './state.js';
import { activeQuery } from './queries.js';
import { basename } from './pure.js';
import { openPath } from './queries.js';
import { curServer, curDb } from './commands.js';
import { ed } from './editcmds.js';
import { run } from './registry.js';

const I = item;

function recentFiles() {
  const list = (studio.settings.general.recentFiles || []).slice(0, 10);
  if (!list.length) return [{ text: '(nenhum)', disabled: true }];
  return list.map((p, i) => ({ text: `${i + 1} ${basename(p)}`, title: p, onClick: () => openPath(p) }));
}

function recentSolutions() {
  const last = studio.settings.tools?.lastSolution;
  if (!last || typeof last !== 'string') return [{ text: '(nenhum)', disabled: true }];
  return [{ text: basename(last), title: last, onClick: () => studio.invoke('./solution.js', 'openSolution', last) }];
}

/** Itens de Relatórios Padrão do módulo admin/server.js; indisponível → null (sem aviso a cada abertura do menu). */
let reportCache = null;
async function reportItems() {
  const s = curServer();
  if (!s) return null;
  try {
    const mod = await import('../admin/server.js');
    if (typeof mod.reportMenuItems !== 'function') return null;
    const items = await Promise.race([Promise.resolve(mod.reportMenuItems(s, curDb())), new Promise((r) => setTimeout(() => r(null), 800))]);
    return Array.isArray(items) && items.length ? items : null;
  } catch { return null; }
}
/** Pré-carrega os itens de Relatórios Padrão (servidor/banco atuais) para o menu Exibir abrir sem esperar. */
export async function refreshReports() { reportCache = await reportItems(); }

const MENUS = [
  ['&Arquivo', () => [
    { text: 'Novo', submenu: [I('file.newQueryCurrent'), I('file.newQueryEngine'), '-', I('file.newProject'), I('file.newFile')] },
    { text: 'Abrir', submenu: [I('file.open'), I('file.openSolution')] },
    '-', I('file.close'), I('file.closeSolution'), '-',
    I('file.save'), I('file.saveAs'), I('file.saveAll'), '-',
    I('file.pageSetup'), I('file.print'), '-',
    { text: 'Arquivos Recentes', submenu: recentFiles }, { text: 'Projetos e Soluções Recentes', submenu: recentSolutions }, '-',
    I('file.connectExplorer'), I('file.disconnectExplorer'), '-', I('file.exit'),
  ]],
  ['&Editar', () => [
    I('edit.undo'), I('edit.redo'), '-', I('edit.cut'), I('edit.copy'), I('edit.paste'), I('edit.delete'), '-', I('edit.selectAll'), '-',
    { text: 'Localizar e Substituir', icon: 'find', submenu: [I('edit.find'), I('edit.replace'), I('edit.findNext'), '-', I('edit.findInFiles')] },
    I('edit.goToLine'), '-',
    { text: 'Avançado', submenu: [I('edit.format'), '-', I('edit.upper'), I('edit.lower'), '-', I('edit.comment'), I('edit.uncomment'), '-', I('edit.indent'), I('edit.outdent')] },
    { text: 'IntelliSense', submenu: [I('edit.listMembers'), I('edit.paramInfo'), '-', I('edit.refreshIntellisense'), '-', I('edit.intellisenseToggle')] },
  ]],
  ['E&xibir', () => {
    const rep = reportCache;
    return [
    I('view.explorer'), I('view.details'), I('view.registered'), I('view.solution'), I('view.templates'), '-',
    I('view.properties'), I('view.errors'), I('view.output'), '-',
    { text: 'Barras de Ferramentas', submenu: [I('view.tbStandard'), I('view.tbSql')] },
    I('view.statusBar'), '-', I('view.fullscreen'),
    ...(rep ? ['-', { text: 'Relatórios Padrão', icon: 'report', submenu: rep }] : []),
  ];
  }],
  ['&Consulta', () => [
    { text: 'Conexão', icon: 'connect', submenu: [I('query.connect'), I('query.disconnect'), I('query.disconnectAll'), '-', I('query.changeConnection')] },
    '-', I('query.execute'), I('query.parse'), I('query.cancel'), '-',
    I('query.estimatedPlan'), I('query.actualPlan'), I('query.clientStats'), '-',
    I('query.design'), I('query.templateParams'), '-',
    { text: 'Resultados Para', submenu: [I('query.resGrid'), I('query.resText'), I('query.resFile')] },
    I('query.sqlcmd'), I('query.options'), '-', I('query.resultsPane'), I('query.saveResults'),
  ]],
  ['&Projeto', () => [I('project.newConnection'), I('project.newQuery'), '-', I('project.show')]],
  ['Ferramen&tas', () => [I('tools.profiler'), I('tools.xevent'), I('tools.activity'), '-', I('tools.errorLog'), I('tools.generateScripts'), I('tools.registerServer'), '-', I('tools.options')]],
  ['&Janela', () => {
    const docs = studio.openDocuments();
    return [
      I('window.new'), I('window.splitH'), I('window.splitV'), I('window.moveMain'), '-', I('window.closeAll'), I('window.reset'), '-', I('window.next'), I('window.prev'),
      ...(docs.length ? ['-', ...docs.slice(0, 9).map((d, i) => ({ text: `${i + 1} ${d.title.replace(/\*$/, '')}`, checked: d === studio.activeDocument, onClick: () => d.focus() }))] : []),
    ];
  }],
  ['A&juda', () => [I('help.shortcuts'), '-', I('help.about')]],
];

let openIdx = -1;
const popupOpen = () => !!document.querySelector('.menu-popup');

function label(t) {
  const i = t.indexOf('&');
  return i < 0 ? [t] : [t.slice(0, i), h('u', null, t[i + 1]), t.slice(i + 2)];
}

export function buildMenubar() {
  const bar = document.getElementById('menubar');
  const els = MENUS.map(([name, build], i) => {
    const el = h('div', { class: 'mb-item', role: 'menuitem', tabIndex: -1,
      onmousedown: (e) => { e.preventDefault(); e.stopPropagation(); if (popupOpen() && openIdx === i) { closeMenus(); setOpen(-1); } else show(i); },
      onmouseenter: () => { if (popupOpen() && openIdx !== i) show(i); } }, ...label(name));
    el._access = (name[name.indexOf('&') + 1] || '').toLowerCase();
    return el;
  });
  bar.append(...els, h('span', { class: 'mb-right', id: 'mb-title' }, ''));

  function setOpen(i) {
    openIdx = i;
    els.forEach((e, j) => e.classList.toggle('open', j === i));
  }
  async function show(i) {
    const r = els[i].getBoundingClientRect();
    closeMenus();
    setOpen(i);
    const items = await MENUS[i][1]();
    if (openIdx !== i) return;
    contextMenu({ x: r.left, y: r.bottom - 1 }, items);
  }
  // fecha o estado "aberto" quando o menu some
  document.addEventListener('mousedown', (e) => { if (!e.target.closest('.menu-popup') && !e.target.closest('.mb-item')) setOpen(-1); }, true);
  document.addEventListener('click', () => { if (!document.querySelector('.menu-popup')) setOpen(-1); }, true);

  // Alt+letra abre o menu
  document.addEventListener('keydown', (e) => {
    if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey || e.key.length !== 1) return;
    const i = els.findIndex((x) => x._access === e.key.toLowerCase());
    if (i >= 0) { e.preventDefault(); show(i); }
  });
  return { show };
}

export { run, ed, activeQuery, curDb };




