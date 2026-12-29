// Relatórios Padrão: menu, documento (cabeçalho do SSMS), seções com gráficos SVG e tabelas. Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, clear, alertBox, errText, toast } from '../ui.js';
import { SERVER_REPORTS, norm, dateText, fmtKb } from './server-report-defs.js';
import { DB_REPORTS, DB_ALIASES } from './server-report-db.js';
import { pieSlices, arcPath, chartScale, fmtNum, csv } from './server-pure.js';
import { saveCsv, serverLabel, nowText } from './server-ui.js';

const PALETTE = ['--accent', '--ok', '--warn', '--error', '#8a6fb8', '#3a8a6e', '#c27a5b', '#6b7c93'];
// Lê do body: o nó da pizza ainda não está no DOM quando as cores são calculadas.
const color = (_el, i) => { const p = PALETTE[i % PALETTE.length]; return p.startsWith('--') ? (getComputedStyle(document.body).getPropertyValue(p).trim() || '#0e639c') : p; };

/** Relatórios que o menu oferece (itens de ui.contextMenu). */
export function reportMenuItems(s, db) {
  const list = db ? DB_REPORTS : SERVER_REPORTS;
  return [
    { text: 'Relatórios Padrão', icon: 'report', submenu: list.map((r) => ({ text: r.title, icon: 'report', onClick: () => standardReport(s, r.title, db) })) },
    { text: 'Relatórios Personalizados...', onClick: () => alertBox('Relatórios personalizados (arquivos .rdl) usam o Reporting Services, que o casSQL não possui.\nUse os Relatórios Padrão deste menu.', 'Relatórios Personalizados', 'warning') },
  ];
}

/** Acha o relatório pelo título (aceita variações de acentuação/caixa e o id). */
export function findReport(name, db) {
  const list = db ? DB_REPORTS : SERVER_REPORTS, k = norm(name);
  const alias = db ? DB_ALIASES[k] : null;
  return list.find((r) => r.id === name || r.id === alias || norm(r.title) === k) || list.find((r) => norm(r.title).includes(k) && k.length > 4) || null;
}

export async function standardReport(s, name, db) {
  const rep = findReport(name, db);
  if (!rep) throw new Error(`Relatório não encontrado: ${name}`);
  const doc = studio.openDocument({
    id: `report:${s.id ?? s.name}:${db || ''}:${rep.id}`, title: `${rep.title}${db ? ` - ${db}` : ''}`, icon: 'report',
    render: (c) => mount(c, s, rep, db),
  });
  return doc;
}

const fmt = (v, c) => {
  if (v == null) return '';
  switch (c.fmt) {
    case 'int': return fmtNum(v);
    case 'num': return fmtNum(v, 2);
    case 'ms': return fmtNum(v, 3);
    case 'kb': return fmtKb(v);
    case 'date': return dateText(v);
    default: return String(v);
  }
};

function tableNode(sec) {
  const cols = sec.columns;
  if (!cols.length || !sec.rows.length) return h('div', { class: 'adm-rep-empty' }, sec.rows.length ? '' : (sec.empty || 'Sem dados.'));
  const body = h('tbody');
  const head = h('tr', null, sec.expand ? h('th', { style: 'width:20px' }) : null, cols.map((c) => h('th', { class: c.align === 'right' ? 'r' : '' }, c.title)));
  sec.rows.forEach((r) => {
    const tr = h('tr', null, sec.expand ? h('td', { class: 'adm-rep-exp' }, h('span', { class: 'tw' }, '+')) : null,
      cols.map((c) => h('td', { class: c.align === 'right' ? 'r' : '', title: c.fmt === 'text' ? String(r[c.key] ?? '') : '' }, fmt(r[c.key], c))));
    body.append(tr);
    if (sec.expand) {
      let sub = null;
      const tw = tr.querySelector('.tw');
      tr.querySelector('.adm-rep-exp').onclick = () => {
        if (sub) { sub.remove(); sub = null; tw.textContent = '+'; return; }
        const ex = sec.expand(r);
        sub = h('tr', { class: 'adm-rep-sub' }, h('td'), h('td', { colSpan: cols.length }, tableNode({ columns: ex.columns, rows: ex.rows, empty: ex.empty })));
        tr.after(sub);
        tw.textContent = '−';
      };
    }
  });
  return h('div', { class: 'adm-rep-tablewrap' }, h('table', { class: 'adm-rep-table' }, h('thead', null, head), body));
}

function pieNode(sec) {
  const items = sec.items.filter((i) => Number(i.value) > 0);
  const el = h('div', { class: 'adm-pie' });
  if (!items.length) return h('div', { class: 'adm-rep-empty' }, 'Sem dados disponíveis no casSQL para esta seção.');
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 120 120'); svg.setAttribute('width', '160'); svg.setAttribute('height', '160');
  const sl = pieSlices(items.map((i) => i.value));
  const legend = h('div', { class: 'adm-pie-legend' });
  items.forEach((it, i) => {
    const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    p.setAttribute('d', arcPath(60, 60, 56, sl[i].start, sl[i].end));
    const col = color(el, i);
    p.setAttribute('fill', col); p.setAttribute('stroke', 'var(--bg)'); p.setAttribute('stroke-width', '1');
    const t = document.createElementNS('http://www.w3.org/2000/svg', 'title'); t.textContent = `${it.label}: ${fmtKb(it.value)}`; p.append(t);
    svg.append(p);
    legend.append(h('div', { class: 'adm-pie-row' }, h('span', { class: 'adm-sw', style: `background:${col}` }), h('span', null, `${it.label}: ${fmtKb(it.value)} (${(sl[i].frac * 100).toLocaleString('pt-BR', { minimumFractionDigits: 1, maximumFractionDigits: 1 })}%)`)));
  });
  el.append(svg, legend);
  return el;
}

function barsNode(sec) {
  const items = sec.items.filter((i) => Number(i.value) >= 0);
  if (!items.length) return h('div', { class: 'adm-rep-empty' }, 'Sem dados disponíveis no casSQL para esta seção.');
  const { max } = chartScale(items.map((i) => Number(i.value)), { minMax: 1 });
  const el = h('div', { class: 'adm-bars' });
  for (const it of items) {
    const pct = Math.max(0, Math.min(100, (Number(it.value) / max) * 100));
    el.append(h('div', { class: 'adm-bar-row' }, h('span', { class: 'adm-bar-label', title: it.label }, it.label),
      h('span', { class: 'adm-bar-track' }, h('span', { class: 'adm-bar-fill', style: `width:${pct}%` })), h('span', { class: 'adm-bar-val' }, sec.unit === 'kb' ? fmtKb(it.value) : fmtNum(it.value))));
  }
  return el;
}

function sectionNode(sec) {
  if (sec.kind === 'note') return h('div', { class: 'adm-note ' + (sec.level === 'warn' ? 'warn' : '') }, icon(sec.level === 'warn' ? 'warning' : 'info'), h('span', null, sec.text));
  const body = sec.kind === 'table' ? tableNode(sec) : sec.kind === 'pie' ? pieNode(sec) : sec.kind === 'bars' ? barsNode(sec)
    : h('table', { class: 'adm-kv' }, sec.items.map(([k, v]) => h('tr', null, h('td', { class: 'k' }, k), h('td', null, v == null ? '' : String(v)))));
  const toggle = h('span', { class: 'tw' }, '−');
  const bodyWrap = h('div', { class: 'adm-rep-sec-body' }, body);
  const head = h('div', { class: 'adm-rep-sec-head', onclick: () => { bodyWrap.hidden = !bodyWrap.hidden; toggle.textContent = bodyWrap.hidden ? '+' : '−'; } }, toggle, ' ', sec.title);
  return h('div', { class: 'adm-rep-sec' }, head, bodyWrap);
}

function mount(container, s, rep, db) {
  const content = h('div', { class: 'adm-rep-content' });
  const stamp = h('div', { class: 'adm-rep-stamp' });
  let secs = [];
  const q = async (sql, inDb) => studio.query(s, sql, inDb || db ? { db: inDb || db } : undefined);
  const load = async () => {
    clear(content).append(h('div', { class: 'adm-dim' }, icon('refresh', 'spin'), ' Carregando relatório...'));
    try {
      secs = await rep.load({ q, db, server: s });
      stamp.textContent = `em ${serverLabel(s)} às ${nowText()}`;
      clear(content).append(...secs.map(sectionNode));
    } catch (e) { clear(content).append(h('div', { class: 'adm-note warn' }, icon('error'), h('span', null, `Falha ao gerar o relatório: ${errText(e)}`))); }
  };
  const exportCsv = async () => {
    const tables = secs.filter((x) => x.kind === 'table' && x.columns?.length && x.rows?.length);
    if (!tables.length) { toast('Este relatório não tem tabelas para exportar.', 'warning'); return; }
    const t = tables.length === 1 ? tables[0] : null;
    if (t) { await saveCsv(`${rep.id}.csv`, t.columns.map((c) => c.title), t.rows.map((r) => t.columns.map((c) => r[c.key]))); return; }
    const text = tables.map((x) => `${x.title}\r\n${csv(x.columns.map((c) => c.title), x.rows.map((r) => x.columns.map((c) => r[c.key])))}`).join('\r\n');
    const path = await studio.saveFileDialog({ title: 'Exportar para Excel (CSV)', defaultName: `${rep.id}.csv`, filters: [['Arquivos CSV', '.csv'], ['Todos os arquivos', '*']] });
    if (path) { await studio.writeFile(path, '\ufeff' + text); toast(`Exportado: ${path}`, 'ok'); }
  };
  const btn = (ic, text, fn, title) => h('button', { class: 'btn', title: title || text, onclick: () => Promise.resolve(fn()).catch((e) => toast(errText(e), 'error', 6000)) }, icon(ic), ' ', text);
  container.append(h('div', { class: 'adm-rep' },
    h('div', { class: 'adm-mon-bar' }, btn('refresh', 'Atualizar', load), btn('file', 'Imprimir', () => printReport(container, rep.title), 'Imprimir ou salvar como PDF'),
      btn('save', 'Exportar para Excel', exportCsv, 'Exporta as tabelas como CSV (abre no Excel)'), btn('file', 'Exportar para PDF', () => printReport(container, rep.title), 'Abre a impressão: escolha "Salvar como PDF"')),
    h('div', { class: 'adm-rep-scroll' },
      h('div', { class: 'adm-rep-head' }, icon('report', 'big'), h('div', null, h('div', { class: 'adm-rep-title' }, rep.title + (db ? ` - ${db}` : '')), stamp, h('div', { class: 'adm-rep-desc' }, rep.description))),
      content)));
  load();
}

/** Imprime só o relatório: janela temporária com o HTML do documento e as folhas de estilo. */
function printReport(container, title) {
  const src = container.querySelector('.adm-rep-scroll');
  if (!src) return;
  const w = window.open('', '_blank', 'width=900,height=700');
  if (!w) { toast('O navegador bloqueou a janela de impressão. Permita pop-ups para este endereço.', 'warning'); return; }
  const css = [...document.querySelectorAll('link[rel=stylesheet]')].map((l) => `<link rel="stylesheet" href="${l.href}">`).join('');
  w.document.write(`<!doctype html><html data-theme="blue"><head><meta charset="utf-8"><title>${title.replace(/[<>&]/g, '')}</title>${css}<style>body{background:#fff;color:#000;overflow:auto;height:auto}.adm-rep-scroll{overflow:visible}</style></head><body>${src.outerHTML}</body></html>`);
  w.document.close();
  w.onload = () => { w.focus(); w.print(); };
}
