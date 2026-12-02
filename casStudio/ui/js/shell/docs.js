// Documentos (abas) no estilo SSMS: fixar, fechar, reordenar, lista de abas, dois grupos de guias (lado a lado ou empilhados).
import { studio } from '../studio.js';
import { h, icon, clear, contextMenu, confirmBox, copyText, toast, errText } from '../ui.js';
import { formatTabTitle, formatWindowTitle } from './pure.js';

const docs = [];                 // ordem global das abas
let active = null;
let mru = [];                    // ids por uso recente (Ctrl+Tab)
let seq = 0;
let group2 = null;               // null | {mode:'v'|'h', docs:Set<doc>, main: doc, side: doc}  (v = lado a lado)
let mainStrip = null;

const bodyEl = () => document.getElementById('docbody');
const tabsEl = () => document.getElementById('doctabs');
const welcomeEl = () => document.getElementById('welcome');
const emit = (n, p) => studio.emit(n, p);
const pathOf = (d) => (d.getPath ? d.getPath() : d.path) || '';

function ensureStrip() {
  if (mainStrip) return;
  const bar = tabsEl();
  mainStrip = h('div', { class: 'doctabs-scroll' });
  const list = h('button', { class: 'doctabs-list', title: 'Janelas ativas', onclick: (e) => {
    const r = e.currentTarget.getBoundingClientRect();
    contextMenu({ x: r.right - 220, y: r.bottom }, docs.map((d) => ({ text: formatTabTitle(d.title, d.dirty), icon: d.icon, checked: d === active, onClick: () => activate(d) })));
  } }, icon('chevronDown'));
  bar.append(mainStrip, list);
  mainStrip.addEventListener('wheel', (e) => { mainStrip.scrollLeft += e.deltaY; e.preventDefault(); }, { passive: false });
  new ResizeObserver(() => bar.classList.toggle('overflow', mainStrip.scrollWidth > mainStrip.clientWidth + 1)).observe(bar);
}

function tabEl(d, strip) {
  const el = h('div', {
    class: 'doctab' + (d === shown(d) ? ' active' : '') + (d.pinned ? ' pinned' : ''), title: d.tooltip || d.title, dataset: { id: d.id },
    onmousedown: (e) => {
      if (e.button === 1) { e.preventDefault(); close(d); }
      else if (e.button === 0 && !e.target.closest('button')) startDrag(e, d, el, strip);
    },
    oncontextmenu: (e) => tabMenu(e, d),
    onauxclick: (e) => { if (e.button === 1) e.preventDefault(); },
  },
  d.icon ? icon(d.icon) : null,
  h('span', { class: 'doctab-title' }, formatTabTitle(d.title, d.dirty)),
  h('button', { class: 'doctab-pin', title: 'Desafixar guia', onclick: () => togglePin(d) }, '📌'),
  h('button', { class: 'doctab-x', title: 'Fechar (Ctrl+F4)', onclick: () => close(d) }, icon('close')));
  d.tab = el;
  return el;
}

/** Documento exibido no grupo de `d`. */
function shown(d) {
  if (!group2) return active;
  return group2.docs.has(d) ? group2.side : group2.main;
}

function fill(strip, list) {
  clear(strip);
  strip.__docs = list;
  for (const d of list) strip.append(tabEl(d, strip));
}

function renderTabs() {
  ensureStrip();
  const grouped = !!group2;
  tabsEl().classList.toggle('hidden', docs.length === 0 || grouped);
  welcomeEl().classList.toggle('hidden', docs.length > 0);
  if (!grouped) { fill(mainStrip, docs); active?.tab?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' }); }
  else {
    const strips = bodyEl().querySelectorAll('.group-strip');
    strips.forEach((s) => fill(s, docs.filter((d) => (s.dataset.g === 'side') === group2.docs.has(d))));
  }
  for (const d of docs) d.el.hidden = d !== shown(d);
  const bar = tabsEl();
  bar.classList.toggle('overflow', !grouped && mainStrip.scrollWidth > mainStrip.clientWidth + 1);
}

function startDrag(e, d, el, strip) {
  const x0 = e.clientX;
  let dragging = false, target = null, side = 'before';
  const clearMarks = () => strip.querySelectorAll('.drop-before,.drop-after').forEach((x) => x.classList.remove('drop-before', 'drop-after'));
  const move = (ev) => {
    if (!dragging && Math.abs(ev.clientX - x0) < 6) return;
    if (!dragging) { dragging = true; document.body.classList.add('dragging-tab'); }
    clearMarks();
    const t = document.elementFromPoint(ev.clientX, ev.clientY)?.closest?.('.doctab');
    target = null;
    if (t && t !== el && strip.contains(t)) {
      const r = t.getBoundingClientRect();
      side = ev.clientX < r.left + r.width / 2 ? 'before' : 'after';
      t.classList.add('drop-' + side);
      target = docs.find((x) => x.tab === t) || null;
    }
  };
  const up = () => {
    removeEventListener('mousemove', move); removeEventListener('mouseup', up);
    document.body.classList.remove('dragging-tab');
    clearMarks();
    if (!dragging) return void activate(d);
    if (target && !!target.pinned === !!d.pinned) {
      docs.splice(docs.indexOf(d), 1);
      docs.splice(docs.indexOf(target) + (side === 'after' ? 1 : 0), 0, d);
    }
    renderTabs();
    activate(d);
  };
  addEventListener('mousemove', move);
  addEventListener('mouseup', up);
}

function togglePin(d) {
  d.pinned = !d.pinned;
  docs.splice(docs.indexOf(d), 1);
  const lastPinned = docs.reduce((n, x, i) => (x.pinned ? i + 1 : n), 0);
  docs.splice(d.pinned ? lastPinned : lastPinned, 0, d);
  renderTabs();
}

function tabMenu(e, d) {
  const others = docs.filter((x) => x !== d && !x.pinned);
  contextMenu(e, [
    { text: 'Fechar', shortcut: 'Ctrl+F4', icon: 'close', onClick: () => close(d) },
    { text: 'Fechar Todos Exceto Este', disabled: !others.length, onClick: () => closeMany(others) },
    { text: 'Fechar Todos', onClick: () => closeMany(docs.filter((x) => !x.pinned || x === d)) },
    '-',
    { text: d.pinned ? 'Desafixar Guia' : 'Fixar Guia', onClick: () => togglePin(d) },
    '-',
    { text: 'Copiar Caminho Completo', icon: 'copy', disabled: !pathOf(d), onClick: () => copyText(pathOf(d)).then(() => toast('Caminho copiado.', 'ok', 1500)) },
    { text: 'Abrir Pasta Recipiente', disabled: !pathOf(d), onClick: () => studio.openContainingFolder?.(pathOf(d)) },
    '-',
    { text: 'Nova Janela de Consulta', icon: 'newQuery', onClick: () => studio.newQueryLike?.(d.api) },
    { text: 'Novo Grupo de Guias Horizontal', disabled: docs.length < 2, onClick: () => splitGroup(d, 'h') },
    { text: 'Novo Grupo de Guias Vertical', disabled: docs.length < 2, onClick: () => splitGroup(d, 'v') },
    { text: 'Mover para o Grupo Principal', disabled: !group2?.docs.has(d), onClick: () => moveToMain(d) },
  ]);
}

// ---------------------------------------------------------------------------------------------
// Grupos de guias
// ---------------------------------------------------------------------------------------------
function buildGroups() {
  const body = bodyEl();
  body.querySelector('.doc-groups')?.remove();
  if (!group2) {
    for (const d of docs) if (d.el.parentElement !== body) body.append(d.el);
    return;
  }
  const mk = (which) => {
    const strip = h('div', { class: 'doctabs-scroll group-strip', dataset: { g: which } });
    const host = h('div', { class: 'doc-host' });
    const g = h('div', { class: 'doc-group ' + which, dataset: { g: which } }, h('div', { class: 'group-tabs' }, strip), host);
    return { g, host };
  };
  const a = mk('main'), b = mk('side');
  body.append(h('div', { class: 'doc-groups ' + group2.mode }, a.g, h('div', { class: 'group-sep' }), b.g));
  for (const d of docs) (group2.docs.has(d) ? b : a).host.append(d.el);
}

function splitGroup(d, mode) {
  if (docs.length < 2) return;
  const first = group2 == null;
  if (first) group2 = { mode, docs: new Set(), main: null, side: null };
  group2.mode = mode;
  group2.docs.add(d);
  const rest = docs.filter((x) => !group2.docs.has(x));
  if (!rest.length) group2.docs.delete(docs.find((x) => x !== d));
  group2.side = d;
  group2.main = docs.find((x) => !group2.docs.has(x));
  buildGroups();
  activate(d);
}

function moveToMain(d) {
  if (!group2) return;
  group2.docs.delete(d);
  group2.main = d;
  if (!group2.docs.size) { group2 = null; tabsEl().classList.remove('hidden'); }
  else if (!group2.side || !group2.docs.has(group2.side)) group2.side = [...group2.docs][0];
  buildGroups();
  activate(d);
}

function dropEmptyGroup() {
  if (group2 && (!group2.docs.size || group2.docs.size === docs.length)) { group2 = null; buildGroups(); }
}

// ---------------------------------------------------------------------------------------------
// Ativar / fechar / abrir
// ---------------------------------------------------------------------------------------------
function activate(d) {
  if (!d || !docs.includes(d)) return;
  const prev = active;
  active = d;
  if (group2) { if (group2.docs.has(d)) group2.side = d; else group2.main = d; }
  mru = [d.id, ...mru.filter((i) => i !== d.id)];
  studio.activeDocument = d.api;
  renderTabs();
  document.title = formatWindowTitle(d.title);
  if (prev !== d) {
    try { (d.api.onActivate || d.onActivate)?.call(d.api); } catch (e) { console.error(e); }
    emit('document-activated', d.api);
  }
}

async function close(d, force = false) {
  if (!docs.includes(d)) return true;
  if (!force) {
    if (d.dirty && d.confirmSave) {
      activate(d);
      const r = await confirmBox(`Salvar alterações em ${d.title.replace(/\*$/, '').split(' - ')[0]}?`, 'cas Management Studio', ['Sim', 'Não', 'Cancelar'], 'warning');
      if (r === null || r === 'Cancelar') return false;
      if (r === 'Sim' && !(await d.confirmSave())) return false;
    }
    try { if ((await (d.api.onClose || d.onClose)?.call(d.api)) === false) return false; } catch (e) { console.error(e); }
  } else { try { await (d.api.onClose || d.onClose)?.call(d.api); } catch (e) { console.error(e); } }
  const i = docs.indexOf(d);
  if (i < 0) return true;
  docs.splice(i, 1);
  mru = mru.filter((x) => x !== d.id);
  group2?.docs.delete(d);
  d.el.remove();
  d.closed = true;
  if (group2) {
    if (group2.main === d) group2.main = docs.find((x) => !group2.docs.has(x)) || null;
    if (group2.side === d) group2.side = [...group2.docs][0] || null;
    dropEmptyGroup();
  }
  if (active === d) {
    active = null;
    const next = docs.find((x) => x.id === mru[0]) || docs[Math.min(i, docs.length - 1)];
    if (next) activate(next);
    else { studio.activeDocument = null; document.title = formatWindowTitle(''); renderTabs(); emit('document-activated', null); }
  } else renderTabs();
  emit('document-closed', d.api);
  return true;
}

async function closeMany(list) {
  for (const d of [...list]) if (!(await close(d))) return false;
  return true;
}

function openDocument({ id, title = 'Documento', icon: ic = 'file', render, onClose, onActivate, path, tooltip } = {}) {
  id = id || 'doc' + ++seq;
  const existing = docs.find((d) => d.id === id);
  if (existing) { activate(existing); return existing.api; }
  const el = h('div', { class: 'doc-page', dataset: { doc: id } });
  const d = { id, title, icon: ic, el, onClose, onActivate, path, tooltip, dirty: false, pinned: false, tab: null };
  const doc = {
    id, el,
    get title() { return d.title; },
    get dirty() { return d.dirty; },
    get path() { return pathOf(d); },
    setTitle(t) { d.title = t; d.tooltip = pathOf(d) || t; renderTabs(); if (active === d) document.title = formatWindowTitle(t); },
    setDirty(b) { d.dirty = !!b; renderTabs(); },
    setPath(p) { d.path = p || undefined; d.tooltip = p || d.title; },
    setPathGetter(fn) { d.getPath = fn; },
    setConfirmSave(fn) { d.confirmSave = fn; },
    close: () => close(d),
    focus: () => activate(d),
  };
  d.api = doc;
  if (onClose) doc.onClose = onClose;
  if (onActivate) doc.onActivate = onActivate;
  docs.push(d);
  if (group2) { (group2.docs.has(active) ? group2.docs : null)?.add(d); }
  buildGroups();
  if (!el.parentElement) bodyEl().append(el);
  active = d;
  try {
    const r = render?.(el, doc);
    if (r?.catch) r.catch((e) => showFail(el, e));
  } catch (e) { showFail(el, e); }
  activate(d);
  return doc;
}

function showFail(el, e) {
  console.error(e);
  el.append(h('div', { class: 'dock-error' }, icon('error'), h('span', null, errText(e))));
}

function cycle(dir) {
  if (docs.length < 2) return;
  activate(docs[(docs.indexOf(active) + dir + docs.length) % docs.length]);
}

/** Ctrl+Tab: pelo histórico de uso (mais recente → anterior). */
function cycleMru() {
  const other = docs.find((d) => d.id === mru[1]);
  if (other) activate(other); else cycle(1);
}

export const docApi = {
  openDocument, activate, close, closeMany, cycle, cycleMru, splitGroup, moveToMain, tabMenu,
  all: () => docs.map((d) => d.api),
  get active() { return active?.api || null; },
  hasDirty: () => docs.some((d) => d.dirty),
  find: (id) => docs.find((d) => d.id === id)?.api || null,
  raw: (api) => docs.find((d) => d.api === api),
  rerender: renderTabs,
  closeAll: () => closeMany([...docs]),
};

