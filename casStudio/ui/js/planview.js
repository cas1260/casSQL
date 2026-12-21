// Plano de execução (estilo SSMS): árvore da direita para a esquerda, tooltip, Propriedades, zoom.
// Dono: agente PLAN. Contrato: README (`renderPlan`, `openPlanDocument`). As funções puras (layout,
// formatação, linhas do tooltip) ficam em toolslib.js (sem DOM) e são testadas em ui/tests/plan.test.mjs.
import { h, icon, contextMenu, propertyGrid, copyText, toast, showError, errText, clear } from './ui.js';
import { studio } from './studio.js';
import { api } from './api.js';
import {
  fmtNum, fmtCost, fmtRows, fmtPct, fmtBytes, arrowWidth, shortObject, nodeTitle, layoutPlan, edgePath, opDescription,
  tooltipRows, nodeProperties, nodeText, planCosts, opIconKey,
} from './toolslib.js';

export {
  fmtNum, fmtCost, fmtRows, fmtPct, fmtBytes, arrowWidth, shortObject, nodeTitle, layoutPlan, edgePath, opDescription,
  tooltipRows, nodeProperties, nodeText, planCosts, opIconKey,
};
// ---------------------------------------------------------------------------------------------
// Ícones dos operadores (SVG 32x32; cor pela categoria em tools.css)
// ---------------------------------------------------------------------------------------------
const GRID = '<rect x="4" y="5" width="24" height="22" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><rect x="4" y="5" width="24" height="6" fill="currentColor"/><path d="M4 17h24M12 11v16M20 11v16" stroke="currentColor" stroke-width="1.4"/>';
const OPI = {
  scan: GRID + '<circle cx="23" cy="23" r="6" class="bgf"/><path d="M20 20l5 3-5 3z" fill="currentColor"/>',
  seek: GRID + '<circle cx="21" cy="21" r="5" class="bgf" stroke="currentColor" stroke-width="2"/><path d="M25 25l4 4" stroke="currentColor" stroke-width="2.5"/>',
  lookup: '<circle cx="11" cy="16" r="6" fill="none" stroke="currentColor" stroke-width="3"/><path d="M17 16h12M25 16v6M29 16v4" stroke="currentColor" stroke-width="3"/>',
  nl: '<rect x="3" y="4" width="11" height="7" fill="currentColor"/><rect x="3" y="21" width="11" height="7" fill="currentColor"/><path d="M14 7.5h10v17H14" fill="none" stroke="currentColor" stroke-width="2.4"/><path d="M17 20l-4 4.5 4 4.5" fill="none" stroke="currentColor" stroke-width="2.4"/>',
  hash: '<path d="M12 4L9 28M23 4l-3 24M4 12h25M3 21h25" stroke="currentColor" stroke-width="3" fill="none"/>',
  merge: '<path d="M3 7h9l10 9h7M3 25h9l10-9" stroke="currentColor" stroke-width="3" fill="none"/><path d="M26 11l4 5-4 5" stroke="currentColor" stroke-width="2.4" fill="none"/>',
  sort: '<path d="M4 7h24M4 14h17M4 21h10M4 28h4" stroke="currentColor" stroke-width="3"/><path d="M27 15v13m-4-4l4 4 4-4" stroke="currentColor" stroke-width="2.4" fill="none"/>',
  top: '<path d="M4 5h24" stroke="currentColor" stroke-width="3"/><path d="M4 12h24M4 18h24M4 24h24" stroke="currentColor" stroke-width="1.6" stroke-dasharray="3 2"/><path d="M16 29V16m-4 4l4-4 4 4" stroke="currentColor" stroke-width="2.4" fill="none"/>',
  compute: '<rect x="3" y="5" width="26" height="22" rx="3" fill="none" stroke="currentColor" stroke-width="2"/><text x="16" y="23" font-size="15" font-style="italic" font-family="serif" text-anchor="middle" fill="currentColor">fx</text>',
  aggregate: '<path d="M25 6H8l9 10-9 10h17" stroke="currentColor" stroke-width="3.2" fill="none" stroke-linejoin="round"/>',
  filter: '<path d="M3 5h26L19 16v10l-6 3V16z" fill="currentColor"/>',
  dml: GRID + '<circle cx="24" cy="24" r="6.5" class="bgf" stroke="currentColor" stroke-width="2"/>',
  constant: '<rect x="4" y="9" width="24" height="14" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><text x="16" y="21" font-size="11" font-family="monospace" font-weight="bold" text-anchor="middle" fill="currentColor">1</text>',
  select: '<circle cx="16" cy="16" r="12" fill="currentColor"/><path d="M23 16H10m5-5l-5 5 5 5" stroke="#fff" stroke-width="3" fill="none" class="bgs"/>',
  concat: '<path d="M3 7h12l8 9M3 25h12l8-9M23 16h6" stroke="currentColor" stroke-width="3" fill="none"/><path d="M3 16h8" stroke="currentColor" stroke-width="3"/>',
  spool: '<ellipse cx="16" cy="8" rx="11" ry="4" fill="currentColor"/><path d="M5 8v16c0 2.2 5 4 11 4s11-1.8 11-4V8c0 2.2-5 4-11 4S5 10.2 5 8z" fill="none" stroke="currentColor" stroke-width="2"/>',
  segment: '<rect x="4" y="5" width="24" height="9" fill="none" stroke="currentColor" stroke-width="2"/><rect x="4" y="18" width="24" height="9" fill="currentColor"/>',
  func: '<rect x="3" y="5" width="26" height="22" rx="3" fill="none" stroke="currentColor" stroke-width="2"/><path d="M8 11h16M8 16h16M8 21h9" stroke="currentColor" stroke-width="1.6"/>',
  stmt: '<path d="M7 3h13l6 6v20H7z" fill="none" stroke="currentColor" stroke-width="2"/><path d="M11 14h11M11 19h11M11 24h7" stroke="currentColor" stroke-width="1.8"/>',
};
const OPCAT = { scan: 'idx', seek: 'idx', lookup: 'idx', nl: 'join', hash: 'join', merge: 'join', sort: 'agg', top: 'misc', compute: 'misc', aggregate: 'agg', filter: 'misc', dml: 'dml', constant: 'misc', select: 'sel', concat: 'misc', spool: 'misc', segment: 'misc', func: 'misc', stmt: 'misc' };

export function opIcon(op, size = 32) {
  const k = opIconKey(op);
  const s = document.createElement('span');
  s.className = `plan-ic c-${OPCAT[k]}`;
  s.innerHTML = `<svg viewBox="0 0 32 32" width="${size}" height="${size}" aria-hidden="true">${OPI[k]}</svg>`;
  return s;
}
// ---------------------------------------------------------------------------------------------
// Interface
// ---------------------------------------------------------------------------------------------
const ZOOMS = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 2];
const SVGNS = 'http://www.w3.org/2000/svg';
const svgEl = (tag, attrs = {}) => {
  const e = document.createElementNS(SVGNS, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
  return e;
};

function hasPlan(p) {
  const r = p.root;
  return !!(r && (r.children?.length || Number(r.est_cost) > 0));
}

function countWarnings(n) {
  return (n.warnings?.length || 0) + (n.children || []).reduce((s, c) => s + countWarnings(c), 0);
}

let tipEl = null;
function hideTip() { tipEl?.remove(); tipEl = null; }
function showTip(ev, content) {
  hideTip();
  tipEl = h('div', { class: 'plan-tip' }, content);
  document.body.append(tipEl);
  const pad = 14;
  const w = tipEl.offsetWidth, hh = tipEl.offsetHeight;
  let x = ev.clientX + pad, y = ev.clientY + pad;
  if (x + w > innerWidth - 6) x = Math.max(6, ev.clientX - w - pad);
  if (y + hh > innerHeight - 6) y = Math.max(6, innerHeight - hh - 6);
  tipEl.style.left = x + 'px';
  tipEl.style.top = y + 'px';
}
function tipTable(title, rows, extra) {
  return [
    h('div', { class: 'plan-tip-title' }, title),
    h('table', null, rows.map(([k, v]) => h('tr', null, h('th', null, k), h('td', null, String(v))))),
    extra || null,
  ];
}
function nodeTip(n) {
  const d = h('div', { class: 'plan-tip-desc' }, opDescription(n.op));
  const w = n.warnings?.length ? h('div', { class: 'plan-tip-warn' }, n.warnings.map((x) => h('div', null, '⚠ ' + x))) : null;
  return [tipTable(n.op, tooltipRows(n), null), d, w];
}

function stripXmlDecl(xml) { return String(xml || '').replace(/^<\?xml[^>]*\?>\s*/, ''); }

/** Abre um texto somente leitura em um documento (XML do plano, plano em texto). */
async function openTextDocument(title, text, language = 'text') {
  const { createEditor } = await import('./editor.js');
  return studio.openDocument({
    id: 'plan-text:' + title + ':' + Date.now(),
    title,
    icon: language === 'text' ? 'text' : 'file',
    render(container) {
      container.classList.add('plan-text-doc');
      createEditor(container, { value: text, readOnly: true, language: 'text', lineNumbers: true });
    },
  });
}

async function savePlan(plan, index) {
  const path = await studio.saveFileDialog({
    title: 'Salvar Plano de Execução Como',
    defaultName: `Plano${index + 1}.sqlplan`,
    filters: [['Plano de Execução do SQL Server', '.sqlplan']],
  });
  if (!path) return;
  await studio.writeFile(path, String(plan.xml || '').replace(/encoding="utf-16"/i, 'encoding="utf-8"'));
  toast('Plano salvo em ' + path, 'ok');
}

/** Desenha os planos em `container`. plans = resposta de /api/plan (`plans`). Retorna {zoomTo, fit, destroy}. */
export function renderPlan(container, plans) {
  clear(container);
  plans = plans?.plans || plans || [];
  container.classList.add('plan-view');
  let zoom = 1;
  let active = 0;
  let selected = null;
  const blocks = [];

  const scroll = h('div', { class: 'plan-scroll', tabIndex: 0 });
  const propsTitle = h('span', { class: 'plan-props-title' }, 'Propriedades');
  const propsBody = h('div', { class: 'plan-props-body' });
  const props = h('div', { class: 'plan-props', hidden: true },
    h('div', { class: 'plan-props-head' }, propsTitle, h('button', { class: 'dlg-x', title: 'Fechar', onclick: () => { props.hidden = true; } }, icon('close'))),
    propsBody);
  const zoomLabel = h('span', { class: 'plan-zoom-label' }, '100%');

  const setZoom = (z, anchor) => {
    const old = zoom;
    zoom = Math.min(2, Math.max(0.25, z));
    for (const b of blocks) b.apply();
    zoomLabel.textContent = Math.round(zoom * 100) + '%';
    if (anchor && old !== zoom) {
      scroll.scrollLeft = (scroll.scrollLeft + anchor.x) * (zoom / old) - anchor.x;
      scroll.scrollTop = (scroll.scrollTop + anchor.y) * (zoom / old) - anchor.y;
    }
  };
  const stepZoom = (dir, anchor) => {
    const next = dir > 0 ? (ZOOMS.find((z) => z > zoom + 0.001) ?? 2) : ([...ZOOMS].reverse().find((z) => z < zoom - 0.001) ?? 0.25);
    setZoom(next, anchor);
  };
  const fit = () => {
    const avail = scroll.clientWidth - 28;
    const need = Math.max(1, ...blocks.map((b) => b.width));
    setZoom(Math.min(1, Math.max(0.25, avail / need)));
    scroll.scrollLeft = 0;
  };

  const select = (entry, plan, idx) => {
    scroll.querySelectorAll('.plan-node.sel').forEach((e) => e.classList.remove('sel'));
    active = idx;
    selected = entry;
    entry.el.classList.add('sel');
    clear(propsBody);
    propsTitle.textContent = `Propriedades — ${entry.node.op}`;
    propsBody.append(propertyGrid(nodeProperties(entry.node)));
    props.hidden = false;
  };

  const menu = (ev, plan, idx, entry) => {
    active = idx;
    const zoomItems = [
      { text: 'Ampliar', onClick: () => stepZoom(1) },
      { text: 'Reduzir', onClick: () => stepZoom(-1) },
      { text: 'Ajustar à Janela', onClick: fit },
      '-',
      ...ZOOMS.map((z) => ({ text: Math.round(z * 100) + '%', checked: Math.abs(z - zoom) < 0.001, onClick: () => setZoom(z) })),
    ];
    contextMenu(ev, [
      { text: 'Salvar Plano de Execução Como...', icon: 'save', onClick: () => savePlan(plan, idx) },
      { text: 'Mostrar XML do Plano de Execução...', icon: 'file', onClick: () => openTextDocument(`Plano${idx + 1}.xml`, stripXmlDecl(plan.xml), 'xml') },
      { text: 'Mostrar Plano de Execução em Texto', icon: 'text', onClick: () => openTextDocument(`Plano${idx + 1}.txt`, plan.text || '') },
      '-',
      entry ? { text: 'Copiar', icon: 'copy', onClick: () => copyText(nodeText(entry.node)) } : { text: 'Copiar Instrução', icon: 'copy', onClick: () => copyText(plan.statement || '') },
      entry ? { text: 'Propriedades', icon: 'properties', onClick: () => select(entry, plan, idx) } : null,
      '-',
      { text: 'Zoom', submenu: zoomItems },
    ]);
  };

  const costs = planCosts(plans);
  plans.forEach((plan, idx) => {
    const pct = costs[idx];
    const withPlan = hasPlan(plan);
    const warn = withPlan ? countWarnings(plan.root) : 0;
    const head = h('div', { class: 'plan-head' },
      h('div', { class: 'plan-head-line' },
        h('b', null, `Consulta ${idx + 1}`), ': ',
        withPlan ? `Custo da consulta (relativo ao lote${plans.some((p) => p.batch !== plan.batch) ? ' ' + plan.batch : ''}): ${fmtPct(pct)}` : 'sem plano de execução (a instrução não lê nem grava dados)',
        warn ? h('span', { class: 'plan-head-warn', title: 'Há avisos nos operadores' }, ` ⚠ ${warn} aviso${warn > 1 ? 's' : ''}`) : null),
      h('div', { class: 'plan-stmt', title: plan.statement }, plan.statement));
    const block = h('section', { class: 'plan-block' + (withPlan ? '' : ' none'), onmousedown: () => { active = idx; } }, head);
    scroll.append(block);

    if (!withPlan) {
      const r = plan.root;
      block.append(h('div', { class: 'plan-noplan' }, opIcon(r.op, 20), h('span', null, r.op)));
      blocks.push({ width: 0, apply() {} });
      return;
    }

    const lay = layoutPlan(plan.root);
    const inner = h('div', { class: 'plan-inner', style: { width: lay.width + 'px', height: lay.height + 'px' } });
    const canvas = h('div', { class: 'plan-canvas', oncontextmenu: (e) => menu(e, plan, idx, null) }, inner);
    const svg = svgEl('svg', { class: 'plan-edges', width: lay.width, height: lay.height });
    inner.append(svg);

    for (const e of lay.edges) {
      const rows = e.to.node.actual_rows ?? e.to.node.est_rows;
      const w = arrowWidth(rows);
      const { d, x2, y2 } = edgePath(e);
      const g = svgEl('g', { class: 'plan-edge' });
      const trimmed = d.replace(new RegExp(`H${x2}$`), `H${x2 + 8}`);
      g.append(svgEl('path', { d: trimmed, class: 'plan-edge-line', 'stroke-width': w }));
      g.append(svgEl('polygon', { class: 'plan-edge-head', points: `${x2},${y2} ${x2 + 9},${y2 - 4 - w / 2} ${x2 + 9},${y2 + 4 + w / 2}` }));
      const hit = svgEl('path', { d, class: 'plan-edge-hit', 'stroke-width': Math.max(10, w + 6) });
      const n = e.to.node;
      const trs = [];
      if (n.actual_rows != null) trs.push(['Número real de linhas', n.actual_rows]);
      trs.push(['Número estimado de linhas', fmtRows(n.est_rows)]);
      if (n.avg_row_size) {
        trs.push(['Tamanho estimado da linha', `${n.avg_row_size} B`]);
        trs.push(['Tamanho estimado dos dados', fmtBytes(Number(n.est_rows) * Number(n.avg_row_size))]);
      }
      hit.addEventListener('mousemove', (ev) => showTip(ev, tipTable('Linhas lidas', trs)));
      hit.addEventListener('mouseleave', hideTip);
      g.append(hit);
      svg.append(g);
    }

    for (const e of lay.nodes) {
      const n = e.node;
      const nw = countWarnings({ warnings: n.warnings, children: [] });
      const [t1, t2] = nodeTitle(n);
      const el = h('div', {
        class: 'plan-node' + (nw ? ' has-warn' : ''), tabIndex: 0,
        style: { left: e.x + 'px', top: e.y + 'px', width: e.w + 'px', height: e.h + 'px' },
        onclick: (ev) => { ev.stopPropagation(); hideTip(); select(e, plan, idx); },
        oncontextmenu: (ev) => { ev.stopPropagation(); select(e, plan, idx); menu(ev, plan, idx, e); },
        onmousemove: (ev) => showTip(ev, nodeTip(n)),
        onmouseleave: hideTip,
        onkeydown: (ev) => { if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); select(e, plan, idx); } },
      },
      opIcon(n.op, 32),
      nw ? h('span', { class: 'plan-warn', title: n.warnings.join('\n') }, '⚠') : null,
      h('div', { class: 'plan-nm' }, t1),
      t2 ? h('div', { class: 'plan-nm2' }, t2) : null,
      n.object ? h('div', { class: 'plan-obj', title: n.object }, shortObject(n.object)) : null,
      h('div', { class: 'plan-cost' }, `Custo: ${fmtPct(n.cost_pct)}`),
      n.actual_rows != null ? h('div', { class: 'plan-act' }, `Real: ${n.actual_rows} de ${fmtRows(n.est_rows)}`) : null);
      e.el = el;
      inner.append(el);
    }

    block.append(canvas);
    blocks.push({
      width: lay.width,
      apply() {
        inner.style.transform = `scale(${zoom})`;
        canvas.style.width = lay.width * zoom + 'px';
        canvas.style.height = lay.height * zoom + 'px';
      },
    });
  });

  if (!plans.length) scroll.append(h('div', { class: 'plan-empty' }, 'Nenhum plano de execução para mostrar.'));

  scroll.addEventListener('wheel', (ev) => {
    if (!ev.ctrlKey) return;
    ev.preventDefault();
    const r = scroll.getBoundingClientRect();
    stepZoom(ev.deltaY < 0 ? 1 : -1, { x: ev.clientX - r.left, y: ev.clientY - r.top });
  }, { passive: false });
  scroll.addEventListener('keydown', (ev) => {
    if (!ev.ctrlKey) return;
    if (ev.key === '+' || ev.key === '=') { ev.preventDefault(); stepZoom(1); }
    else if (ev.key === '-') { ev.preventDefault(); stepZoom(-1); }
    else if (ev.key === '0') { ev.preventDefault(); setZoom(1); }
  });
  scroll.addEventListener('click', () => {
    scroll.querySelectorAll('.plan-node.sel').forEach((e) => e.classList.remove('sel'));
    selected = null;
  });

  const cur = () => plans[Math.min(active, plans.length - 1)];
  const bar = h('div', { class: 'plan-toolbar' },
    h('button', { class: 'tb-btn with-text', title: 'Reduzir (Ctrl+–)', onclick: () => stepZoom(-1) }, h('span', null, '−')),
    zoomLabel,
    h('button', { class: 'tb-btn with-text', title: 'Ampliar (Ctrl++)', onclick: () => stepZoom(1) }, h('span', null, '+')),
    h('button', { class: 'tb-btn with-text', title: 'Ajustar à janela', onclick: fit }, h('span', null, 'Ajustar à janela')),
    h('button', { class: 'tb-btn with-text', title: 'Tamanho real (Ctrl+0)', onclick: () => setZoom(1) }, h('span', null, '100%')),
    h('span', { class: 'tb-sep' }),
    h('button', { class: 'tb-btn with-text', title: 'Salvar Plano de Execução Como...', onclick: () => cur() && savePlan(cur(), active).catch(showError) }, icon('save'), h('span', null, 'Salvar plano')),
    h('button', { class: 'tb-btn with-text', title: 'Mostrar XML do Plano de Execução', onclick: () => cur() && openTextDocument(`Plano${active + 1}.xml`, stripXmlDecl(cur().xml), 'xml').catch(showError) }, icon('file'), h('span', null, 'XML')),
    h('button', { class: 'tb-btn with-text', title: 'Mostrar o painel Propriedades', onclick: () => { props.hidden = !props.hidden; } }, icon('properties'), h('span', null, 'Propriedades')));

  container.append(bar, h('div', { class: 'plan-body' }, scroll, props));
  setZoom(1);
  requestAnimationFrame(() => { if (blocks.some((b) => b.width > scroll.clientWidth - 28 && scroll.clientWidth > 0)) fit(); });

  return {
    zoomTo: (z) => setZoom(z),
    fit,
    get selected() { return selected?.node || null; },
    destroy() { hideTip(); clear(container); },
  };
}

/** Plano estimado de `sql` em um documento próprio. */
export async function openPlanDocument(server, sql, db, title = 'Plano de Execução Estimado') {
  let res;
  try {
    res = await api.plan(server.conn, sql, { db: db || server.database });
  } catch (e) {
    await showError(errText(e), 'Plano de Execução');
    return null;
  }
  return studio.openDocument({
    id: 'plan-doc:' + Date.now(),
    title,
    icon: 'plan',
    render(container) { renderPlan(container, res.plans); },
  });
}

/** Alias para o QUERY: plano de uma resposta de /api/plan em uma aba de resultados. */
export function planPaneForQuery(container, response) {
  return renderPlan(container, response);
}
