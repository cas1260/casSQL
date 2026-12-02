// Detalhes do Pesquisador de Objetos (F7): lista dos filhos do nó selecionado, navegação, pesquisa e menu de contexto.
import { h, icon, clear, errText, showError, toast, contextMenu } from './ui.js';
import { studio } from './studio.js';
import * as M from './explorer-meta.js';
import * as DM from './details-meta.js';
import { childrenOf } from './explorer-load.js';
import { buildMenu, defaultAction } from './explorer-menu.js';
import { deleteObjects, renameObject } from './explorer-actions.js';

const CHUNK = 400;
const DOC_ID = 'oe-details';
let current = null;

const keyOf = (s) => (s ? [s.server?.id, s.db || '', s.kind, s.folder || '', s.schema || '', s.name || '', s.parentName || ''].join('|') : '');

export async function openDetails(selection) {
  const sel = selection || studio.explorer?.getSelection() || null;
  if (current) { current.doc.focus?.(); if (sel) current.view.follow(sel); return current.doc; }
  const doc = await studio.openDocument({
    id: DOC_ID, title: 'Detalhes do Pesquisador de Objetos', icon: 'table',
    render: (container, d) => { current = { doc: d, view: new DetailsView(container, sel) }; },
    onClose: () => { current?.view.destroy(); current = null; },
  });
  return doc;
}

/** Colunas/itens para testes e para quem quiser reaproveitar. */
export { DM as meta };

class DetailsView {
  constructor(container, sel) {
    this.container = container;
    this.history = [];
    this.pos = -1;
    this.loc = null;
    this.items = [];
    this.view = [];
    this.rendered = 0;
    this.selected = new Set();
    this.anchor = -1;
    this.sort = { col: 0, dir: 1 };
    this.mode = 'list';
    this.seq = 0;
    this.unsubs = [];
    this.build();
    this.unsubs.push(studio.on('selection-changed', (s) => { if (s && this.followSel) this.follow(s); }));
    this.unsubs.push(studio.on('objects-changed', (p) => { if (this.loc && p?.server === this.loc.sel.server) this.reload(); }));
    this.unsubs.push(studio.on('server-disconnected', (s) => { if (this.loc?.sel.server === s) this.empty('O servidor foi desconectado.'); }));
    this.followSel = true;
    if (sel) this.follow(sel); else this.empty('Selecione um nó no Pesquisador de Objetos.');
  }

  destroy() { for (const u of this.unsubs) u(); this.io.disconnect(); }
  show() { this.container.closest('.doc, [data-doc]')?.dispatchEvent?.(new Event('focus')); }

  build() {
    const btn = (ic, title, fn) => h('button', { class: 'tb-btn', title, onclick: () => Promise.resolve(fn()).catch(showError) }, icon(ic));
    this.btnBack = btn('up', 'Voltar', () => this.go(-1)); this.btnBack.firstChild.style.transform = 'rotate(-90deg)';
    this.btnFwd = btn('down', 'Avançar', () => this.go(1)); this.btnFwd.firstChild.style.transform = 'rotate(-90deg)';
    this.btnUp = btn('up', 'Subir um nível', () => this.up());
    this.btnRefresh = btn('refresh', 'Atualizar', () => this.reload());
    this.crumbs = h('div', { class: 'od-crumbs' });
    this.search = h('input', { class: 'inp', placeholder: 'Pesquisar (use % como curinga)', title: 'Pesquisar objetos pelo nome neste banco ou servidor. Enter pesquisa; Esc limpa.',
      onkeydown: (e) => { if (e.key === 'Enter') this.doSearch().catch(showError); else if (e.key === 'Escape') { this.search.value = ''; if (this.mode === 'search') this.reload(); } e.stopPropagation(); } });
    this.bar = h('div', { class: 'od-bar' }, this.btnBack, this.btnFwd, this.btnUp, this.btnRefresh, this.crumbs,
      h('div', { class: 'od-search' }, this.search, btn('find', 'Pesquisar', () => this.doSearch())));
    this.thead = h('thead');
    this.tbody = h('tbody');
    this.table = h('table', { class: 'od-table' }, this.thead, this.tbody);
    this.body = h('div', { class: 'od-body', tabIndex: 0 }, this.table);
    this.msg = h('div', { class: 'od-empty', hidden: true });
    this.status = h('div', { class: 'od-status' });
    this.root = h('div', { class: 'od' }, this.bar, this.body, this.msg, this.status);
    this.container.append(this.root);
    this.io = new IntersectionObserver((es) => { for (const en of es) if (en.isIntersecting) en.target._more?.(); }, { root: this.body, rootMargin: '300px' });
    this.tbody.addEventListener('click', (e) => { const tr = e.target.closest('tr[data-i]'); if (tr) this.pick(Number(tr.dataset.i), e); });
    this.tbody.addEventListener('dblclick', (e) => { const tr = e.target.closest('tr[data-i]'); if (tr) this.activate(this.view[Number(tr.dataset.i)]).catch(showError); });
    this.tbody.addEventListener('contextmenu', async (e) => {
      const tr = e.target.closest('tr[data-i]'); if (!tr) return;
      const i = Number(tr.dataset.i);
      if (!this.selected.has(i)) this.pick(i, {});
      e.preventDefault();
      await this.menu({ x: e.clientX, y: e.clientY });
    });
    this.body.addEventListener('keydown', (e) => this.onKey(e));
    this.updateNav();
  }

  // ------------------------------------------------------------------------------------------
  // Navegação
  async follow(sel) {
    let target = sel;
    let trail;
    const ex = studio.explorer;
    const container = sel.node ? sel.node.d.expandable : sel.expandable;
    if (!container && sel.node?.parent && ex) target = ex.selectionOf(sel.node.parent);
    const focus = target === sel ? null : sel;
    if (target.node && ex) {
      trail = [];
      for (let n = target.node; n; n = n.parent) trail.unshift({ sel: ex.selectionOf(n), label: n.d.kind === 'server' ? n.d.server.name : n.d.label });
    }
    if (this.loc && keyOf(this.loc.sel) === keyOf(target) && this.mode === 'list') { if (focus) this.focusItem(focus); return; }
    await this.navigate(target, { trail, focus });
  }

  async navigate(sel, { trail, focus, push = true } = {}) {
    if (!trail) trail = [...(this.loc?.trail || []).slice(0, 0), { sel, label: sel.label || sel.name || '' }];
    const loc = { sel, trail };
    if (push) { this.history.splice(this.pos + 1); this.history.push(loc); this.pos = this.history.length - 1; }
    this.loc = loc;
    this.mode = 'list';
    this.search.value = '';
    this.updateNav();
    this.drawCrumbs();
    await this.load(focus);
  }

  go(d) {
    const p = this.pos + d;
    if (p < 0 || p >= this.history.length) return;
    this.pos = p;
    this.loc = this.history[p];
    this.mode = 'list';
    this.updateNav(); this.drawCrumbs();
    return this.load();
  }

  up() {
    const t = this.loc?.trail;
    if (!t || t.length < 2) return;
    const parent = t[t.length - 2];
    return this.navigate(parent.sel, { trail: t.slice(0, -1) });
  }

  updateNav() {
    this.btnBack.disabled = this.pos <= 0;
    this.btnFwd.disabled = this.pos >= this.history.length - 1;
    this.btnUp.disabled = !(this.loc?.trail?.length > 1);
    this.btnRefresh.disabled = !this.loc;
  }

  drawCrumbs() {
    clear(this.crumbs);
    const t = this.loc?.trail || [];
    t.forEach((c, i) => {
      if (i) this.crumbs.append(h('span', { class: 'od-sep' }, '›'));
      const last = i === t.length - 1 && this.mode === 'list';
      this.crumbs.append(h('span', { class: 'od-crumb' + (last ? ' last' : ''), onclick: last ? null : () => this.navigate(c.sel, { trail: t.slice(0, i + 1) }) }, c.label));
    });
    if (this.mode === 'search') this.crumbs.append(h('span', { class: 'od-sep' }, '›'), h('span', { class: 'od-crumb last' }, `Pesquisa: ${this.search.value}`));
  }

  reload() { return this.mode === 'search' ? this.doSearch() : this.load(); }

  // ------------------------------------------------------------------------------------------
  // Carregamento
  empty(text) {
    this.items = []; this.view = [];
    clear(this.thead); clear(this.tbody);
    this.msg.hidden = false; this.msg.textContent = text;
    this.body.hidden = true;
    this.status.textContent = '';
  }

  async load(focus) {
    const my = ++this.seq;
    const sel = this.loc.sel;
    this.msg.hidden = false; this.msg.textContent = 'Carregando...'; this.body.hidden = true;
    let kids;
    try {
      kids = await childrenOf(DM.childCtx(sel), null);
    } catch (e) {
      if (my !== this.seq) return;
      this.empty(`Erro: ${errText(e)}`); return;
    }
    if (my !== this.seq) return;
    const ctx = DM.childCtx(sel);
    this.items = kids.map((d) => ({ d, sel: DM.selectionFromDesc(ctx, d) }));
    this.cols = DM.columnsFor(sel.folder, this.items.find((i) => i.d.kind !== 'folder')?.d.kind);
    this.sort = { col: 0, dir: 1 };
    this.apply(focus);
    this.enrich(sel, my).catch(() => {});
  }

  /** Linhas/espaço (tabelas) e tamanho (bancos) chegam depois da lista, sem travar a tela. */
  async enrich(sel, my) {
    const f = sel.folder;
    if (f === 'tables') {
      const rows = await studio.query(sel.server, M.sqlAllTableSpace(), { db: sel.db });
      if (my !== this.seq) return;
      const by = new Map(rows.map((r) => [String(r.object_id), r]));
      for (const it of this.items) { const r = by.get(String(it.d.extra?.object_id)); if (r) { it.d.rows = Number(r.row_count); it.d.used_kb = Number(r.used_kb); } }
    } else if (f === 'databases' || f === 'databases-system') {
      const sizes = await studio.query(sel.server, DM.sqlDbSizes());
      if (my !== this.seq) return;
      const by = new Map(sizes.map((r) => [String(r.database_id), Number(r.kb)]));
      const online = [];
      for (const it of this.items) {
        if (it.d.kind !== 'database') continue;
        const kb = by.get(String(it.d.extra?.database_id));
        if (kb != null) it.d.size_kb = kb;
        if (!M.databaseOffline(it.d.extra || {})) online.push(it);
      }
      this.apply(null, true);
      await Promise.all(online.map(async (it) => {
        try {
          const r = await studio.query(sel.server, DM.sqlDbUsed(it.d.name));
          if (my === this.seq && r[0]?.kb != null && it.d.size_kb != null) it.d.free_kb = Math.max(0, it.d.size_kb - Number(r[0].kb));
        } catch { /* banco inacessível: deixa em branco */ }
      }));
      if (my !== this.seq) return;
    } else return;
    this.apply(null, true);
  }

  apply(focus, keepScroll) {
    const col = this.cols[this.sort.col] || this.cols[0];
    const keepSel = keepScroll ? new Set([...this.selected].map((i) => keyOf(this.view[i]?.sel))) : null;
    this.view = DM.sortRows(this.items, col, this.sort.dir);
    this.selected.clear();
    if (keepSel) this.view.forEach((it, i) => { if (keepSel.has(keyOf(it.sel))) this.selected.add(i); });
    const top = this.body.scrollTop;
    this.msg.hidden = this.view.length > 0 ? true : false;
    this.msg.textContent = this.view.length ? '' : 'Não há itens para mostrar.';
    this.body.hidden = false;
    this.drawHead();
    clear(this.tbody);
    this.rendered = 0;
    this.renderMore();
    if (focus) this.focusItem(focus);
    if (keepScroll) this.body.scrollTop = top;
    const n = this.view.length;
    this.status.textContent = `${n} ${n === 1 ? 'item' : 'itens'}`;
  }

  drawHead() {
    clear(this.thead);
    this.thead.append(h('tr', null, this.cols.map((c, i) => h('th', { class: c.num ? 'num' : '', style: c.width ? `width:${c.width}px` : null, title: 'Clique para ordenar',
      onclick: () => { this.sort = { col: i, dir: this.sort.col === i ? -this.sort.dir : 1 }; this.apply(null); } },
    c.title + (this.sort.col === i ? (this.sort.dir > 0 ? ' ▲' : ' ▼') : '')))));
  }

  renderMore() {
    this.tbody.querySelector('tr.od-more')?.remove();
    const end = Math.min(this.view.length, this.rendered + CHUNK);
    const frag = document.createDocumentFragment();
    for (let i = this.rendered; i < end; i++) frag.append(this.row(i));
    this.tbody.append(frag);
    this.rendered = end;
    if (end < this.view.length) {
      const tr = h('tr', { class: 'od-more' }, h('td', { colSpan: this.cols.length }, `Carregando mais itens (${end} de ${this.view.length})...`));
      tr._more = () => { this.io.unobserve(tr); this.renderMore(); };
      this.tbody.append(tr);
      this.io.observe(tr);
    }
  }

  row(i) {
    const it = this.view[i];
    const tr = h('tr', { 'data-i': i, class: this.selected.has(i) ? 'sel' : '' });
    this.cols.forEach((c, ci) => {
      const v = c.get(it.d);
      tr.append(h('td', { class: c.num ? 'num' : '', title: String(v ?? '') }, ci === 0
        ? h('span', { class: 'od-name' + (it.d.disabled ? ' oe-disabled' : '') + (it.d.italic ? ' oe-italic' : '') }, icon(it.d.icon || 'file'), h('span', null, v)) : v));
    });
    return tr;
  }

  // ------------------------------------------------------------------------------------------
  // Seleção
  pick(i, e) {
    if (e.shiftKey && this.anchor >= 0) {
      if (!e.ctrlKey && !e.metaKey) this.selected.clear();
      for (let j = Math.min(i, this.anchor); j <= Math.max(i, this.anchor); j++) this.selected.add(j);
    } else if (e.ctrlKey || e.metaKey) { if (this.selected.has(i)) this.selected.delete(i); else this.selected.add(i); this.anchor = i; }
    else { this.selected.clear(); this.selected.add(i); this.anchor = i; }
    this.paintSel();
    const it = this.view[i];
    if (it) studio.emit('details-selection', it.sel);
  }

  paintSel() {
    for (const tr of this.tbody.querySelectorAll('tr[data-i]')) tr.classList.toggle('sel', this.selected.has(Number(tr.dataset.i)));
  }

  focusItem(sel) {
    const i = this.view.findIndex((x) => keyOf(x.sel) === keyOf(sel));
    if (i < 0) return;
    while (this.rendered <= i) this.renderMore();
    this.selected.clear(); this.selected.add(i); this.anchor = i;
    this.paintSel();
    this.tbody.querySelector(`tr[data-i="${i}"]`)?.scrollIntoView({ block: 'nearest' });
  }

  selections() { return [...this.selected].sort((a, b) => a - b).map((i) => this.view[i].sel); }

  async activate(it) {
    if (!it) return;
    const s = it.sel;
    if (defaultAction(s)) return;
    if (it.d.expandable || s.expandable) {
      const trail = [...(this.mode === 'search' ? [] : this.loc.trail), { sel: s, label: it.d.kind === 'database' ? it.d.name : it.d.label }];
      const ex = studio.explorer;
      if (ex && this.mode === 'list') {
        const parent = this.loc.sel.node || ex.findNode(this.loc.sel);
        const child = parent && (await ex.expand(parent), parent.kids?.find((k) => keyOf(ex.selectionOf(k)) === keyOf(s)));
        if (child) { ex.select(child); return; }
      }
      await this.navigate(s, { trail });
    }
  }

  async menu(at) {
    const sels = this.selections();
    if (!sels.length) return;
    const items = await buildMenu(sels, {
      refresh: () => this.reload(),
      filterTarget: () => false,
    });
    if (items.length) contextMenu(at, items);
  }

  onKey(e) {
    const n = this.view.length;
    if (!n) return;
    const cur = this.anchor >= 0 ? this.anchor : 0;
    const to = (j) => { j = Math.max(0, Math.min(n - 1, j)); while (this.rendered <= j) this.renderMore(); this.pick(j, { shiftKey: e.shiftKey }); this.anchor = e.shiftKey ? this.anchor : j; this.tbody.querySelector(`tr[data-i="${j}"]`)?.scrollIntoView({ block: 'nearest' }); e.preventDefault(); };
    switch (e.key) {
      case 'ArrowDown': to(cur + 1); return;
      case 'ArrowUp': to(cur - 1); return;
      case 'Home': to(0); return;
      case 'End': to(n - 1); return;
      case 'Enter': e.preventDefault(); this.activate(this.view[cur]).catch(showError); return;
      case 'Backspace': e.preventDefault(); this.up(); return;
      case 'F5': e.preventDefault(); this.reload(); return;
      case 'F2': e.preventDefault(); if (this.selected.size === 1) renameObject(this.view[cur].sel).catch(showError); return;
      case 'Delete': e.preventDefault(); deleteObjects(this.selections()).catch(showError); return;
      case 'ContextMenu': { e.preventDefault(); const tr = this.tbody.querySelector(`tr[data-i="${cur}"]`)?.getBoundingClientRect(); this.menu(tr ? { x: tr.left + 30, y: tr.bottom } : { x: 100, y: 100 }); return; }
      case 'a': case 'A': if (e.ctrlKey) { e.preventDefault(); this.view.forEach((_, i) => this.selected.add(i)); this.paintSel(); } return;
      default:
    }
  }

  // ------------------------------------------------------------------------------------------
  // Pesquisar
  async doSearch() {
    const pat = DM.searchPattern(this.search.value);
    if (!pat) { if (this.mode === 'search') { this.mode = 'list'; this.drawCrumbs(); await this.load(); } return; }
    const sel = this.loc?.sel;
    if (!sel) return;
    const my = ++this.seq;
    this.mode = 'search';
    this.drawCrumbs();
    this.msg.hidden = false; this.msg.textContent = 'Pesquisando...'; this.body.hidden = true;
    const S = sel.server;
    const found = [];
    let dbs;
    try {
      if (sel.db) dbs = [sel.db];
      else {
        const all = await studio.query(S, M.sqlDatabases(null));
        const dbRows = await studio.query(S, DM.searchDatabasesSql(pat));
        for (const r of dbRows) found.push({ kind: 'database', db: r.name, name: r.name, schema: null, type: 'Banco de Dados', created: r.create_date, extra: all.find((a) => a.name === r.name) });
        dbs = all.filter((r) => !M.databaseOffline(r)).map((r) => r.name);
      }
      for (const db of dbs) {
        if (found.length >= 1000) break;
        try { for (const r of await studio.query(S, DM.searchObjectsSql(db, pat, 500 - 0))) found.push({ kind: DM.TYPE_TO_KIND[String(r.type).trim()] || 'table', db, name: r.name, schema: r.schema, type: String(r.type).trim(), created: r.create_date }); } catch { /* sem acesso */ }
      }
    } catch (e) { if (my === this.seq) this.empty(`Erro: ${errText(e)}`); return; }
    if (my !== this.seq) return;
    const TL = { U: 'Tabela', V: 'Exibição', P: 'Procedimento Armazenado', PC: 'Procedimento Armazenado', FN: 'Função', IF: 'Função', TF: 'Função', FS: 'Função', FT: 'Função', AF: 'Função', SN: 'Sinônimo', SO: 'Sequência' };
    this.items = found.map((f) => {
      const label = f.kind === 'database' ? f.name : `${f.schema}.${f.name}`;
      const d = { kind: f.kind, label, icon: f.kind === 'database' ? 'database' : f.kind, expandable: ['database', 'table', 'view', 'procedure', 'function'].includes(f.kind), schema: f.schema, name: f.name, db: f.db, objectType: f.type, extra: { create_date: f.created, ...f.extra }, search: TL[f.type] || f.type };
      return { d, sel: { server: S, db: f.db, kind: f.kind, folder: null, schema: f.schema, name: f.name, parentName: null, objectType: f.type, label, extra: d.extra, system: false, disabled: false, node: null, expandable: d.expandable } };
    });
    this.cols = [{ key: 'name', title: 'Nome', width: 260, get: (d) => d.label, sort: (d) => String(d.label).toLowerCase() }, { key: 'type', title: 'Tipo', width: 160, get: (d) => d.search || 'Banco de Dados' },
      { key: 'db', title: 'Banco de Dados', width: 150, get: (d) => d.db || '' }, { key: 'created', title: 'Data de Criação', width: 150, get: (d) => DM.fmtDate(d.extra?.create_date), sort: (d) => String(d.extra?.create_date ?? '') }];
    this.sort = { col: 0, dir: 1 };
    this.apply(null);
    this.status.textContent = `${this.items.length} resultado(s) para "${this.search.value}"` + (this.items.length >= 1000 ? ' (limitado a 1000)' : '');
    if (!this.items.length) { this.msg.hidden = false; this.msg.textContent = 'Nenhum objeto encontrado.'; }
  }
}

export { toast };
