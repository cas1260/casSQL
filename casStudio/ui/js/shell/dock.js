// Painéis encaixáveis (esquerda, direita, inferior) com abas, auto-ocultar, fechar e layout salvo em localStorage.
import { h, icon, clear, errText } from '../ui.js';

const KEY = 'casstudio.layout.v1';
const SIDES = ['left', 'right', 'bottom'];
const SIZES = { left: 280, right: 300, bottom: 210 };
const MIN = { left: 140, right: 140, bottom: 80 };

const svg = (inner, cls = '') => { const s = h('span', { class: 'ic ' + cls }); s.innerHTML = `<svg viewBox="0 0 16 16" width="16" height="16">${inner}</svg>`; return s; };
const PIN_ON = '<path d="M5 2h6v1.5l-1 1v3.5l2 2v1H8.5v4h-1v-4H4v-1l2-2V4.5l-1-1z" fill="currentColor"/>';
const PIN_OFF = '<path d="M2 5.5h1.5l1 1h3.5l2-2h1.5v7H8l-2-2H4.5l-1 1H2z" fill="currentColor"/>';

/** defs: [{id, title, side, icon, mount(container) → void|Promise}] */
export function createDock(defs, hooks = {}) {
  const els = Object.fromEntries(SIDES.map((s) => [s, document.getElementById('dock-' + s)]));
  const dockEl = document.getElementById('dock');
  const byId = Object.fromEntries(defs.map((d) => [d.id, d]));
  let state;
  const nodes = {};
  let overlay = null;

  const defaults = () => ({
    sizes: { ...SIZES }, active: {},
    panels: Object.fromEntries(defs.map((d) => [d.id, { side: d.side, visible: !!d.visible, autohide: false }])),
  });
  const load = () => {
    const d = defaults();
    try {
      const s = JSON.parse(localStorage.getItem(KEY) || 'null');
      if (s) {
        Object.assign(d.sizes, s.sizes || {});
        Object.assign(d.active, s.active || {});
        for (const [id, p] of Object.entries(s.panels || {})) if (d.panels[id]) Object.assign(d.panels[id], { visible: !!p.visible, autohide: !!p.autohide });
      }
    } catch { /* layout corrompido: usa o padrão */ }
    return d;
  };
  const save = () => { try { localStorage.setItem(KEY, JSON.stringify(state)); } catch { /* sem storage */ } };

  function nodeFor(id) {
    if (nodes[id]) return nodes[id];
    const def = byId[id];
    const body = h('div', { class: 'dock-body' });
    const pinBtn = h('button', { class: 'dock-btn', title: 'Ocultar Automaticamente', onclick: () => api.setAutohide(id, !state.panels[id].autohide) });
    const closeBtn = h('button', { class: 'dock-btn', title: 'Fechar', onclick: () => api.hide(id) }, icon('close'));
    const titleText = h('span', { class: 'dock-title-text' }, def.title);
    const title = h('div', { class: 'dock-title', ondblclick: () => api.setAutohide(id, !state.panels[id].autohide) }, def.icon ? icon(def.icon) : null, titleText, pinBtn, closeBtn);
    const el = h('div', { class: 'dock-panel', dataset: { panel: id }, onmousedown: () => { for (const n of Object.values(nodes)) n.el.classList.toggle('active', n.el === el); } }, title, body);
    nodes[id] = { el, body, titleText, pinBtn, mounted: false };
    return nodes[id];
  }

  function mountIfNeeded(id) {
    const n = nodeFor(id);
    if (n.mounted) return;
    n.mounted = true;
    const fail = (e) => {
      clear(n.body);
      n.body.append(h('div', { class: 'dock-error' }, icon('error'), h('span', null, `Não foi possível carregar "${byId[id].title}": ${errText(e)}`),
        h('button', { class: 'btn', onclick: () => { n.mounted = false; clear(n.body); mountIfNeeded(id); } }, 'Tentar novamente')));
    };
    try { const r = byId[id].mount(n.body, api); if (r?.catch) r.catch(fail); } catch (e) { fail(e); }
  }

  const idsOn = (side, autohide) => defs.filter((d) => state.panels[d.id].side === side && state.panels[d.id].visible && state.panels[d.id].autohide === autohide).map((d) => d.id);

  function closeOverlay() {
    if (!overlay) return;
    const { id } = overlay;
    overlay.off();
    overlay.box.remove();
    overlay = null;
    nodeFor(id).el.classList.remove('in-overlay');
  }

  function openOverlay(id) {
    closeOverlay();
    const side = state.panels[id].side;
    mountIfNeeded(id);
    const n = nodeFor(id);
    const box = h('div', { class: 'dock-autohide ' + side, style: side === 'bottom' ? { height: state.sizes.bottom + 'px' } : { width: state.sizes[side] + 'px' } });
    box.append(n.el);
    n.el.classList.add('in-overlay');
    dockEl.append(box);
    const host = els[side];
    const dr = dockEl.getBoundingClientRect(), hr = host.getBoundingClientRect();
    if (side === 'left') Object.assign(box.style, { left: hr.right - dr.left + 'px', top: '0', bottom: '0' });
    else if (side === 'right') Object.assign(box.style, { right: dr.right - hr.left + 'px', top: '0', bottom: '0' });
    else Object.assign(box.style, { left: '0', right: '0', bottom: dr.bottom - hr.top + 'px', width: 'auto' });
    const onDown = (e) => { if (!box.contains(e.target) && !e.target.closest('.rail-tab') && !e.target.closest('.menu-popup') && !e.target.closest('.dlg-overlay')) closeOverlay(); };
    document.addEventListener('mousedown', onDown, true);
    overlay = { id, box, off: () => document.removeEventListener('mousedown', onDown, true) };
    hooks.onShow?.(id);
  }

  function renderSide(side) {
    const host = els[side];
    const docked = idsOn(side, false), hidden = idsOn(side, true);
    if (overlay && state.panels[overlay.id].side === side) closeOverlay();
    for (const c of [...host.children]) c.remove();
    host.classList.toggle('empty', !docked.length && !hidden.length);
    if (!docked.length && !hidden.length) return;
    const horizontal = side === 'bottom';
    let active = state.active[side];
    if (!docked.includes(active)) active = docked[0];
    if (active) state.active[side] = active;

    const parts = [];
    if (docked.length) {
      for (const id of docked) mountIfNeeded(id);
      const box = h('div', { class: 'dock-box ' + side, style: horizontal ? { height: state.sizes.bottom + 'px' } : { width: state.sizes[side] + 'px' } });
      const n = nodeFor(active);
      n.pinBtn.replaceChildren(svg(PIN_ON)); n.pinBtn.title = 'Ocultar Automaticamente';
      box.append(n.el);
      if (docked.length > 1) {
        box.append(h('div', { class: 'dock-tabs' }, docked.map((id) => h('div', { class: 'dock-tab' + (id === active ? ' active' : ''), onclick: () => api.show(id) }, byId[id].title))));
      }
      const bar = h('div', { class: 'dock-splitter ' + (horizontal ? 'h' : 'v'), onmousedown: (e) => dragSize(e, side, box, bar) });
      parts.push(side === 'left' ? [box, bar] : [bar, box]);
    }
    if (hidden.length) {
      const rail = h('div', { class: 'dock-rail ' + (horizontal ? 'h' : 'v') }, hidden.map((id) => h('div', { class: 'rail-tab', title: 'Clique para mostrar', onclick: () => (overlay?.id === id ? closeOverlay() : openOverlay(id)) }, byId[id].title)));
      parts.push(rail);
    }
    const ordered = side === 'left' ? [parts.find((p) => !Array.isArray(p) && p.classList?.contains('dock-rail')), ...parts.filter((p) => Array.isArray(p)).flat()] : parts.flat();
    host.append(...ordered.filter(Boolean));
    host.classList.toggle('empty', false);
  }

  function dragSize(e, side, box, bar) {
    e.preventDefault();
    closeOverlay();
    bar.classList.add('drag');
    const horizontal = side === 'bottom';
    document.body.classList.add(horizontal ? 'resizing-h' : 'resizing-v');
    const total = () => (horizontal ? dockEl.getBoundingClientRect().height : dockEl.getBoundingClientRect().width);
    const move = (ev) => {
      const r = box.getBoundingClientRect();
      let size = side === 'left' ? ev.clientX - r.left : side === 'right' ? r.right - ev.clientX : r.bottom - ev.clientY;
      size = Math.max(MIN[side], Math.min(size, total() - 200));
      state.sizes[side] = Math.round(size);
      if (horizontal) box.style.height = size + 'px'; else box.style.width = size + 'px';
    };
    const up = () => {
      bar.classList.remove('drag');
      document.body.classList.remove('resizing-h', 'resizing-v');
      removeEventListener('mousemove', move); removeEventListener('mouseup', up);
      save();
      hooks.onResize?.();
    };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  }

  const api = {
    renderAll() { SIDES.forEach(renderSide); },
    isVisible: (id) => !!state.panels[id]?.visible,
    show(id) {
      const p = state.panels[id];
      if (!p) return;
      p.visible = true;
      state.active[p.side] = id;
      save();
      renderSide(p.side);
      if (p.autohide) openOverlay(id); else hooks.onShow?.(id);
    },
    hide(id) {
      const p = state.panels[id];
      if (!p) return;
      if (overlay?.id === id) closeOverlay();
      p.visible = false;
      save();
      renderSide(p.side);
      hooks.onHide?.(id);
    },
    toggle(id) { if (state.panels[id].visible && !state.panels[id].autohide) api.hide(id); else api.show(id); },
    setAutohide(id, on) {
      const p = state.panels[id];
      closeOverlay();
      p.autohide = !!on;
      p.visible = true;
      save();
      renderSide(p.side);
    },
    setTitle(id, t) { nodeFor(id).titleText.textContent = t; },
    body: (id) => { mountIfNeeded(id); return nodeFor(id).body; },
    focus(id) { api.show(id); nodeFor(id).el.querySelector('input, [tabindex], button')?.focus(); },
    reset() {
      closeOverlay();
      state = defaults();
      for (const d of defs) state.panels[d.id].visible = !!d.visible;
      save();
      api.renderAll();
    },
    mountedIds: () => Object.keys(nodes).filter((id) => nodes[id].mounted),
  };

  state = load();
  api.renderAll();
  return api;
}
