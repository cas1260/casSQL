// Pesquisador de Objetos (árvore de servidores/bancos/objetos). Contrato: README (ObjectExplorer, nodeProperties).
// Metadados e rótulos: explorer-meta.js · carregamento dos filhos: explorer-load.js · menus: explorer-menu.js ·
// diálogos: explorer-dialogs.js, explorer-props.js.
import { h, icon, clear, contextMenu, confirmBox, showError, errText, toast, copyText } from './ui.js';
import { studio } from './studio.js';
import { api } from './api.js';
import * as M from './explorer-meta.js';
import { childrenOf } from './explorer-load.js';
import { buildMenu, defaultAction } from './explorer-menu.js';
import { filterDialog } from './explorer-dialogs.js';
import { deleteObjects, renameObject } from './explorer-actions.js';

export { nodeProperties } from './explorer-props.js';
export { contextMenuFor } from './explorer-menu.js';

const CHUNK = 300;
const isFatal = (e) => (e?.response?.messages || []).some((m) => m.kind === 'error' && Number(m.severity) >= 20);
const WITH_KIDS = ['table', 'view', 'procedure', 'function'];
// Pasta do README → pastas internas recarregadas.
const FOLDER_MAP = {
  databases: ['databases', 'databases-system', 'snapshots'], tables: ['tables', 'tables-system'], views: ['views', 'views-system'], synonyms: ['synonyms'],
  procedures: ['procedures', 'procedures-system'], functions: ['functions', 'functions-table', 'functions-scalar', 'functions-aggregate', 'functions-system'],
  types: ['types', 'types-system', 'types-udt', 'types-table', 'types-clr'], sequences: ['sequences'], 'db-triggers': ['db-triggers'], users: ['users'],
  roles: ['roles', 'db-roles', 'app-roles'], schemas: ['schemas'], logins: ['logins'], 'server-roles': ['server-roles'], credentials: ['credentials'],
  'linked-servers': ['linked-servers'], 'backup-devices': ['backup-devices'], jobs: ['jobs'], operators: ['operators'], alerts: ['alerts'],
};

export class ObjectExplorer {
  constructor(container) {
    this.container = container;
    this.roots = [];
    this.selected = new Set();
    this.primary = null;
    this.cursor = null;
    this.filters = new Map();
    this.dead = new Set();
    this.listeners = new Map();
    this.unsubs = [];
    this.build();
    this.unsubs.push(studio.on('objects-changed', (p) => this.onObjectsChanged(p)));
    this.unsubs.push(studio.on('server-disconnected', (s) => this.removeServer(s)));
  }

  // ------------------------------------------------------------------------------------------
  // Eventos próprios (selection-changed) — também repassado ao barramento do studio.
  on(ev, cb) {
    if (!this.listeners.has(ev)) this.listeners.set(ev, new Set());
    this.listeners.get(ev).add(cb);
    return () => this.listeners.get(ev).delete(cb);
  }
  emit(ev, payload) {
    for (const cb of this.listeners.get(ev) || []) try { cb(payload); } catch (e) { console.error(e); }
    if (ev === 'selection-changed') studio.emit('selection-changed', payload);
  }

  build() {
    const mk = (ic, text, title, onClick) => h('button', { class: 'tb-btn' + (text ? ' with-text' : ''), title, onclick: () => Promise.resolve(onClick()).catch(showError) }, ic ? icon(ic) : null, text ? h('span', null, text) : null);
    this.btn = {
      connect: mk('connect', 'Conectar ▾', 'Conectar', (e) => this.connectMenu()),
      disconnect: mk('disconnect', null, 'Desconectar', () => this.disconnectSelected()),
      stop: mk('stop', null, 'Parar', () => this.stopLoading()),
      filter: mk('filter', null, 'Filtro', () => this.filterSelected()),
      refresh: mk('refresh', null, 'Atualizar', () => this.refreshSelected()),
      collapse: mk(null, null, 'Recolher Tudo', () => this.collapseAll()),
    };
    this.btn.collapse.append(h('span', { class: 'oe-collapse-ic' }, '⊟'));
    this.btn.connect.onclick = () => this.connectMenu();
    this.btn.stop.disabled = true;
    this.bar = h('div', { class: 'toolbar oe-bar' }, this.btn.connect, h('div', { class: 'tb-sep' }), this.btn.disconnect, this.btn.stop, this.btn.filter, this.btn.refresh, this.btn.collapse);
    this.tree = h('div', { class: 'oe-tree', tabIndex: 0, role: 'tree' });
    this.empty = h('div', { class: 'oe-empty' }, 'Nenhum servidor conectado. Use Conectar para abrir o Pesquisador de Objetos.');
    this.root = h('div', { class: 'oe oe-root' }, this.bar, this.empty, this.tree);
    this.container.append(this.root);
    this.io = new IntersectionObserver((entries) => {
      for (const en of entries) if (en.isIntersecting) en.target._more?.();
    }, { root: this.tree, rootMargin: '200px' });

    const rowOf = (e) => e.target.closest?.('.oe-row');
    this.tree.addEventListener('click', (e) => {
      const row = rowOf(e); if (!row) return;
      const n = row._n;
      if (e.target.closest('.oe-tw')) { this.select(n); this.toggle(n); return; }
      this.select(n, { add: e.ctrlKey || e.metaKey, range: e.shiftKey });
    });
    this.tree.addEventListener('dblclick', (e) => {
      const row = rowOf(e); if (!row) return;
      if (e.target.closest('.oe-tw')) return;
      this.activate(row._n);
    });
    this.tree.addEventListener('contextmenu', (e) => {
      const row = rowOf(e);
      if (!row) return;
      if (!this.selected.has(row._n)) this.select(row._n);
      this.showMenu(e);
    });
    this.tree.addEventListener('keydown', (e) => this.onKey(e));
    this.tree.addEventListener('mousedown', (e) => {
      const row = rowOf(e);
      if (row?._n.d.folder === 'columns') this.prefetchColumns(row._n);
    });
    this.tree.addEventListener('dragstart', (e) => {
      const row = rowOf(e);
      if (!row) return;
      const nodes = this.selected.has(row._n) ? [...this.selected] : [row._n];
      const txt = nodes.map((n) => this.dragText(n)).filter(Boolean).join(', ');
      if (!txt) {
        e.preventDefault();
        if (row._n.d.folder === 'columns') toast('Expanda a pasta Colunas antes de arrastar.', 'warning');
        return;
      }
      e.dataTransfer.setData('text/plain', txt);
      e.dataTransfer.effectAllowed = 'copy';
    });
    this.updateButtons();
  }

  destroy() {
    for (const u of this.unsubs) u();
    this.io.disconnect();
    this.root.remove();
  }

  // ------------------------------------------------------------------------------------------
  // Nós
  makeNode(d, parent) {
    const n = { d, parent, kids: null, open: false, loading: false, depth: parent ? parent.depth + 1 : 0, el: null, rendered: 0, loadFailed: false, baseLabel: d.label };
    return n;
  }

  buildEl(n) {
    const d = n.d;
    n.twEl = h('span', { class: 'oe-tw' });
    n.icEl = icon(d.icon || 'file');
    n.lbEl = h('span', { class: 'oe-label' });
    n.row = h('div', {
      class: 'oe-row', role: 'treeitem', style: { paddingLeft: 4 + n.depth * 16 + 'px' },
      draggable: !!M.dragText({ ...d, server: null }) || d.folder === 'columns',
    }, n.twEl, n.icEl, n.lbEl);
    n.row._n = n;
    n.box = h('div', { class: 'oe-kids', hidden: true });
    n.el = h('div', { class: 'oe-node' }, n.row, n.box);
    this.paint(n);
    return n.el;
  }

  paint(n) {
    if (!n.el) return;
    const d = n.d;
    n.lbEl.textContent = d.label;
    n.row.title = d.tooltip || d.label;
    n.row.classList.toggle('oe-disabled', !!d.disabled);
    n.row.classList.toggle('oe-italic', !!d.italic);
    n.row.classList.toggle('oe-system', !!d.system);
    n.row.classList.toggle('oe-selected', this.selected.has(n));
    n.row.classList.toggle('oe-primary', this.primary === n);
    n.row.classList.toggle('oe-dead', d.kind === 'server' && this.dead.has(d.server.id));
    n.twEl.textContent = d.expandable ? (n.open ? '▾' : '▸') : '';
    n.row.setAttribute('aria-expanded', d.expandable ? String(n.open) : '');
    const ic = d.kind === 'server' && this.dead.has(d.server.id) ? 'serverOff' : (n.loading ? null : d.icon || 'file');
    const el = n.loading ? icon('refresh', 'spin') : icon(ic);
    n.icEl.replaceWith(el);
    n.icEl = el;
  }

  ctxOf(n) {
    let server = null, db = null;
    for (let x = n; x; x = x.parent) {
      if (!db && x.d.kind === 'database') db = x.d.db;
      if (x.d.kind === 'server') server = x.d.server;
    }
    return { server, db };
  }

  selectionOf(n) {
    const d = n.d;
    const { server, db } = this.ctxOf(n);
    let kind = d.kind;
    if (kind === 'folder' && d.folder === 'databases') kind = 'databases';
    let schema = d.schema ?? null, parentName = d.parentName ?? null, name = d.name ?? null;
    if (d.kind === 'folder' && n.parent && WITH_KIDS.includes(n.parent.d.kind)) { schema = n.parent.d.schema; parentName = n.parent.d.name; }
    if (d.kind === 'server') name = server.name;
    return { server, db, kind, folder: d.folder || null, schema, name, parentName, objectType: d.objectType || null, label: d.label, extra: d.extra || null, system: !!d.system, disabled: !!d.disabled, node: n };
  }

  // ------------------------------------------------------------------------------------------
  // Servidores
  addServer(s) {
    if (this.roots.some((r) => r.d.server === s || r.d.server.id === s.id)) return;
    const d = { kind: 'server', server: s, icon: 'server', expandable: true, label: this.serverLabel(s), name: s.name };
    const n = this.makeNode(d, null);
    this.roots.push(n);
    this.tree.append(this.buildEl(n));
    this.empty.hidden = true;
    this.select(n);
    this.expand(n).catch(() => {});
    return n;
  }

  serverLabel(s) {
    const info = ['casSQL ' + (s.product_version || s.version || '').trim(), s.login || s.user].filter((x) => x && x.trim() !== 'casSQL').join(' - ');
    return `${s.name} (${info})`;
  }

  removeServer(s) {
    const i = this.roots.findIndex((r) => r.d.server === s || r.d.server.id === s?.id);
    if (i < 0) return;
    const [n] = this.roots.splice(i, 1);
    for (const x of [...this.selected]) if (this.rootOf(x) === n) this.selected.delete(x);
    if (this.primary && this.rootOf(this.primary) === n) this.primary = null;
    n.el?.remove();
    this.empty.hidden = this.roots.length > 0;
    const next = this.roots[Math.min(i, this.roots.length - 1)];
    if (next) this.select(next); else this.emit('selection-changed', null);
    this.updateButtons();
  }

  rootOf(n) { while (n.parent) n = n.parent; return n; }

  markDisconnected(server) {
    this.dead.add(server.id);
    const r = this.roots.find((x) => x.d.server === server);
    if (r) { r.d.label = this.serverLabel(server) + ' — desconectado'; this.paint(r); }
  }

  async reconnect(server) {
    const res = await api.connect({ like: server.conn });
    server.conn = res.conn; server.spid = res.spid;
    this.dead.delete(server.id);
    const r = this.roots.find((x) => x.d.server === server);
    if (r) { r.d.label = this.serverLabel(server); await this.reload(r); }
    toast('Reconectado a ' + server.name, 'ok');
  }

  // ------------------------------------------------------------------------------------------
  // Expandir / carregar
  toggle(n) { return n.open ? this.collapse(n) : this.expand(n); }

  collapse(n) {
    if (!n.open) return;
    n.open = false;
    n.box.hidden = true;
    this.paint(n);
    for (const x of [...this.selected]) if (x !== n && this.isUnder(x, n)) { this.selected.delete(x); this.paint(x); }
    if (this.primary && this.primary !== n && this.isUnder(this.primary, n)) this.select(n);
  }

  isUnder(x, anc) { for (let p = x.parent; p; p = p.parent) if (p === anc) return true; return false; }

  async expand(n, opts = {}) {
    if (!n.d.expandable) return;
    if (n.kids === null || n.loadFailed) await this.load(n);
    if (n.kids === null || !n.el) return;
    if (!n.kids.length) { n.d.expandable = false; this.paint(n); return; }
    n.open = true;
    n.box.hidden = false;
    this.paint(n);
    if (opts.restore) for (const k of n.kids) if (k.d.expandable && opts.restore.has(this.pathKey(k))) await this.expand(k, opts);
  }

  pathKey(n) {
    const parts = [];
    for (let x = n; x; x = x.parent) parts.push(`${x.d.kind}:${x.d.folder || ''}:${x.d.schema || ''}.${x.d.name ?? x.baseLabel}`);
    return parts.join('/');
  }

  filterKey(n) {
    const { server, db } = this.ctxOf(n);
    let f = n.d.folder;
    if (f && f.startsWith('functions-')) f = 'functions';
    return `${server.id}|${db || ''}|${f}`;
  }

  filterFor(n) {
    let x = n;
    if (n.d.folder?.startsWith('functions-') && n.parent?.d.folder === 'functions') x = n.parent;
    return this.filters.get(this.filterKey(x)) || null;
  }

  loadContext(n) {
    const { server, db } = this.ctxOf(n);
    const d = n.d;
    const c = { server, db, kind: d.kind, folder: d.folder, schema: d.schema, name: d.name, parentName: d.parentName };
    if (d.kind === 'folder' && n.parent && WITH_KIDS.includes(n.parent.d.kind)) { c.schema = n.parent.d.schema; c.parentName = n.parent.d.name; }
    return c;
  }

  load(n) {
    if (n.loadPromise) return n.loadPromise;
    n.loading = true;
    const token = (n.token = Symbol());
    this.paint(n);
    this.updateButtons();
    const ctx = this.loadContext(n);
    n.loadPromise = (async () => {
      let kids, failed = false;
      try {
        kids = await childrenOf(ctx, this.filterFor(n));
      } catch (e) {
        failed = true;
        kids = [M.infoNode(`(Erro: ${errText(e)})`, true)];
        if (e?.name !== 'SqlError' || isFatal(e)) await this.checkAlive(ctx.server);
      }
      if (n.token !== token) { n.kids = null; return; }
      n.kids = kids.map((d) => this.makeNode(d, n));
      n.loadFailed = failed;
      n.rendered = 0;
      if (n.el) { clear(n.box); this.renderMore(n); }
    })().finally(() => {
      if (n.token === token) n.token = null;
      n.loading = false; n.loadPromise = null;
      this.paint(n); this.updateButtons();
    });
    return n.loadPromise;
  }

  /** Conexão perdida = falha de transporte ou erro fatal do servidor (severidade >= 20, ex.: sessão em estado KILL). */
  async checkAlive(server) {
    try {
      const r = await studio.exec(server, 'SELECT 1', { noThrow: true });
      if (r?.messages?.some((m) => m.kind === 'error' && Number(m.severity) >= 20)) this.markDisconnected(server);
    } catch (e) { if (e?.name !== 'SqlError' || isFatal(e)) this.markDisconnected(server); }
  }

  renderMore(n) {
    n.box.querySelector(':scope > .oe-more')?.remove();
    const end = Math.min(n.kids.length, n.rendered + CHUNK);
    const frag = document.createDocumentFragment();
    for (let i = n.rendered; i < end; i++) { const k = n.kids[i]; frag.append(k.el || this.buildEl(k)); }
    n.box.append(frag);
    n.rendered = end;
    if (end < n.kids.length) {
      const more = h('div', { class: 'oe-more', style: { paddingLeft: 4 + (n.depth + 1) * 16 + 'px' } }, `Carregando mais itens (${end} de ${n.kids.length})...`);
      more._more = () => { this.io.unobserve(more); this.renderMore(n); };
      n.box.append(more);
      this.io.observe(more);
    }
  }

  stopLoading() {
    const cancel = new Set();
    const walk = (n) => { if (n.loading) { n.token = null; cancel.add(this.ctxOf(n).server); } n.kids?.forEach(walk); };
    this.roots.forEach(walk);
    for (const s of cancel) api.cancel(s.conn).catch(() => {});
    if (cancel.size) studio.status('Operação cancelada.', 'info');
  }

  /** Recarrega o nó mantendo a expansão. */
  async reload(n) {
    const restore = new Set();
    const collect = (x) => { if (x.open) restore.add(this.pathKey(x)); x.kids?.forEach(collect); };
    collect(n);
    const wasOpen = n.open;
    const selKeys = new Set([...this.selected].filter((x) => x !== n && this.isUnder(x, n)).map((x) => this.pathKey(x)));
    const primKey = this.primary && this.primary !== n && this.isUnder(this.primary, n) ? this.pathKey(this.primary) : null;
    n.token = null; n.loadPromise = null;
    n.kids = null; n.loadFailed = false; n.rendered = 0;
    if (n.box) clear(n.box);
    for (const x of [...this.selected]) if (x !== n && this.isUnder(x, n)) this.selected.delete(x);
    n.open = false;
    if (n.box) n.box.hidden = true;
    this.paint(n);
    if (wasOpen || n.d.kind === 'server') await this.expand(n, { restore });
    if (selKeys.size || primKey) this.restoreSelection(n, selKeys, primKey);
  }

  restoreSelection(root, keys, primKey) {
    const found = [];
    const walk = (x) => { for (const k of x.kids || []) { if (keys.has(this.pathKey(k)) || this.pathKey(k) === primKey) found.push(k); walk(k); } };
    walk(root);
    const prim = found.find((k) => this.pathKey(k) === primKey);
    if (!found.length || !prim) { this.select(root); return; }
    for (const k of found) this.selected.add(k);
    this.primary = prim; this.cursor = prim;
    for (const k of found) this.paint(k);
    this.emit('selection-changed', this.getSelection());
  }

  forEachNode(fn, list = this.roots) {
    for (const n of list) { fn(n); if (n.kids) this.forEachNode(fn, n.kids); }
  }

  findNode(sel) {
    let found = null;
    this.forEachNode((n) => {
      if (found) return;
      const s = this.selectionOf(n);
      if (s.server === sel.server && (s.db || null) === (sel.db || null) && s.kind === sel.kind && (s.folder || null) === (sel.folder || null)
        && (s.schema || null) === (sel.schema || null) && (s.name || null) === (sel.name || null) && (s.parentName || null) === (sel.parentName || null)) found = n;
    });
    return found;
  }

  /** README: refresh(s, {db, folder}) — sem folder atualiza o banco (ou o servidor) inteiro. */
  async refresh(s, opts = {}) {
    const root = this.roots.find((r) => r.d.server === s || r.d.server.id === s?.id);
    if (!root) return;
    const { db, folder } = opts;
    const targets = [];
    if (folder) {
      const names = new Set(FOLDER_MAP[folder] || [folder]);
      this.forEachNode((n) => {
        if (this.rootOf(n) !== root || n.kids === null || !names.has(n.d.folder)) return;
        if (db && this.ctxOf(n).db !== db) return;
        targets.push(n);
      }, [root]);
    } else if (db) {
      this.forEachNode((n) => { if (this.rootOf(n) === root && n.d.kind === 'database' && n.d.db === db && n.kids !== null) targets.push(n); }, [root]);
    } else targets.push(root);
    // nós aninhados já serão recarregados pelo pai
    const top = targets.filter((t) => !targets.some((o) => o !== t && this.isUnder(t, o)));
    for (const t of top) await this.reload(t);
  }

  onObjectsChanged(p) {
    if (!p?.server) return;
    this.refresh(p.server, { db: p.db, folder: p.folder }).catch((e) => console.error(e));
  }

  async refreshNode(n) {
    const t = n.d.kind === 'error' ? n.parent : n;
    if (t) await this.reload(t);
  }

  async refreshSelected() {
    const nodes = [...this.selected];
    const top = nodes.filter((t) => !nodes.some((o) => o !== t && this.isUnder(t, o)));
    for (const n of top) await this.refreshNode(n);
  }

  collapseAll() {
    const walk = (n) => { n.kids?.forEach(walk); if (n.open) { n.open = false; n.box.hidden = true; this.paint(n); } };
    this.roots.forEach(walk);
    const first = this.roots.find((r) => r === this.rootOf(this.primary || this.roots[0] || {}));
    if (first) this.select(first);
  }

  // ------------------------------------------------------------------------------------------
  // Seleção
  visibleRows() {
    return [...this.tree.querySelectorAll('.oe-row')].filter((r) => r.offsetParent !== null);
  }

  select(n, { add = false, range = false } = {}) {
    if (!n) return;
    const target = n;
    const before = new Set(this.selected);
    if (range && this.primary) {
      const rows = this.visibleRows();
      const a = rows.indexOf(this.primary.row), b = rows.indexOf(n.row);
      if (a >= 0 && b >= 0) {
        if (!add) this.selected.clear();
        for (const r of rows.slice(Math.min(a, b), Math.max(a, b) + 1)) this.selected.add(r._n);
        n = this.primary;
      }
    } else if (add) {
      if (this.selected.has(n) && this.selected.size > 1) { this.selected.delete(n); n = [...this.selected].pop(); } else this.selected.add(n);
      this.primary = n;
    } else {
      this.selected.clear();
      this.selected.add(n);
    }
    if (!range) this.primary = n;
    this.cursor = target;
    for (const x of new Set([...before, ...this.selected])) this.paint(x);
    n.row?.scrollIntoView({ block: 'nearest' });
    this.updateButtons();
    this.emit('selection-changed', this.getSelection());
  }

  getSelection() {
    return this.primary ? this.selectionOf(this.primary) : null;
  }
  getSelections() { return [...this.selected].map((n) => this.selectionOf(n)); }

  focus() { this.tree.focus(); }

  updateButtons() {
    const p = this.primary;
    const busy = (() => { let b = false; this.forEachNode((n) => { if (n.loading) b = true; }); return b; })();
    this.btn.stop.disabled = !busy;
    this.btn.disconnect.disabled = !p;
    this.btn.refresh.disabled = !p;
    const f = p && this.filterTargetOf(p);
    this.btn.filter.disabled = !f;
    this.btn.filter.classList.toggle('active', !!(f && M.filterActive(this.filters.get(this.filterKey(f)))));
  }

  // ------------------------------------------------------------------------------------------
  // Ações
  async connectMenu() {
    const r = this.btn.connect.getBoundingClientRect();
    contextMenu({ x: r.left, y: r.bottom }, [{ text: 'Mecanismo de Banco de Dados...', icon: 'server', onClick: () => studio.connectDialog() }]);
  }

  async disconnectSelected() {
    const p = this.primary;
    if (!p) return;
    await studio.disconnectServer(this.ctxOf(p).server);
  }

  filterTargetOf(n) {
    for (let x = n; x; x = x.parent) {
      const f = x.d.folder;
      if (x.d.kind === 'folder' && f && (M.FILTERABLE[f] || (f.startsWith('functions-') && true))) {
        return f.startsWith('functions-') && x.parent?.d.folder === 'functions' ? x.parent : x;
      }
      if (x.d.kind !== 'folder' && x !== n) break;
    }
    return null;
  }

  async filterSelected() {
    const t = this.primary && this.filterTargetOf(this.primary);
    if (t) await this.setFilter(t);
  }

  async setFilter(n) {
    const key = this.filterKey(n);
    const cols = M.FILTERABLE[n.d.folder] || ['name', 'schema', 'owner', 'created'];
    const res = await filterDialog(n.baseLabel, cols, this.filters.get(key) || null);
    if (res === null) return;
    if (res === false || !M.filterActive(res)) this.filters.delete(key); else this.filters.set(key, res);
    await this.applyFilterLabel(n);
    await this.reload(n.d.folder === 'functions' ? n : n);
    if (!n.open) await this.expand(n);
  }

  clearFilter(n) {
    this.filters.delete(this.filterKey(n));
    return this.applyFilterLabel(n).then(() => this.reload(n));
  }

  applyFilterLabel(n) {
    const f = this.filters.get(this.filterKey(n));
    const active = M.filterActive(f);
    n.d.label = active ? `${n.baseLabel} (filtrado)` : n.baseLabel;
    n.d.tooltip = active ? M.filterSummary(f) : null;
    this.paint(n);
    return Promise.resolve();
  }

  hasFilter(n) { return M.filterActive(this.filters.get(this.filterKey(n))); }

  activate(n) {
    if (!defaultAction(this.selectionOf(n))) this.toggle(n);
  }

  async prefetchColumns(n) {
    if (n.colCache || n.colLoading) return;
    n.colLoading = true;
    try {
      const kids = n.kids ?? await childrenOf(this.loadContext(n), null);
      n.colCache = kids.filter((k) => k.kind === 'column').map((k) => k.name);
    } catch { /* o arraste só não terá texto */ } finally { n.colLoading = false; }
  }

  dragText(n) {
    if (n.d.folder === 'columns') {
      const names = n.colCache || n.kids?.filter((k) => k.d.kind === 'column').map((k) => k.d.name);
      return names?.length ? M.columnsDragText(names) : null;
    }
    return M.dragText(n.d.kind === 'server' ? { ...n.d, name: n.d.server.name } : n.d);
  }

  async showMenu(e) {
    e.preventDefault?.();
    const at = e.type === 'contextmenu' && (e.clientX || e.clientY) ? { x: e.clientX, y: e.clientY } : null;
    const sels = [...this.selected].map((n) => this.selectionOf(n));
    const items = await buildMenu(sels, {
      refresh: (sel) => this.refreshNode(sel.node || this.findNode(sel)),
      filter: (sel) => this.setFilter(this.filterTargetOf(sel.node)),
      clearFilter: (sel) => this.clearFilter(this.filterTargetOf(sel.node)),
      filterActive: (sel) => { const t = sel.node && this.filterTargetOf(sel.node); return !!t && this.hasFilter(t); },
      filterTarget: (sel) => !!(sel.node && this.filterTargetOf(sel.node)),
      expand: (sel) => this.expand(sel.node),
      reconnect: (sel) => this.reconnect(sel.server),
      isDead: (sel) => this.dead.has(sel.server.id),
      explorer: this,
    });
    if (!items.length) return;
    const r = this.primary.row.getBoundingClientRect();
    contextMenu(at || { x: r.left + 24, y: r.bottom }, items);
  }

  // ------------------------------------------------------------------------------------------
  // Teclado
  onKey(e) {
    if (e.target !== this.tree) return;
    let rows = this.visibleRows();
    const cur = (this.cursor || this.primary)?.row;
    const i = rows.indexOf(cur);
    const go = (j) => {
      if (j >= rows.length) { // fim da lista renderizada: materializa o próximo bloco preguiçoso
        const m = this.tree.querySelector('.oe-more');
        if (m?._more) { m._more(); rows = this.visibleRows(); }
      }
      j = Math.max(0, Math.min(rows.length - 1, j));
      if (rows[j]) this.select(rows[j]._n, { range: e.shiftKey });
      e.preventDefault();
    };
    switch (e.key) {
      case 'ArrowDown': go(i + 1); return;
      case 'ArrowUp': go(i - 1); return;
      case 'Home': go(0); return;
      case 'End': go(rows.length - 1); return;
      case 'PageDown': go(i + 15); return;
      case 'PageUp': go(i - 15); return;
      case 'ArrowRight': {
        const n = this.primary; if (!n) return;
        e.preventDefault();
        if (n.d.expandable && !n.open) this.expand(n);
        else if (n.open && n.kids?.length) this.select(n.kids[0]);
        return;
      }
      case 'ArrowLeft': {
        const n = this.primary; if (!n) return;
        e.preventDefault();
        if (n.open) this.collapse(n); else if (n.parent) this.select(n.parent);
        return;
      }
      case 'Enter': if (this.primary) { e.preventDefault(); this.activate(this.primary); } return;
      case 'F5': e.preventDefault(); this.refreshSelected().catch(showError); return;
      case 'F2': e.preventDefault(); this.renameSelected().catch(showError); return;
      case 'Delete': e.preventDefault(); this.deleteSelected().catch(showError); return;
      case 'ContextMenu': this.showMenu(e); return;
      case 'F10': if (e.shiftKey) this.showMenu(e); return;
      case 'a': case 'A':
        if (e.ctrlKey) { e.preventDefault(); const sib = this.primary?.parent?.kids || this.roots; this.selected.clear(); sib.forEach((x) => this.selected.add(x)); sib.forEach((x) => this.paint(x)); }
        else this.typeAhead(e);
        return;
      default:
        if (e.key.length === 1 && !e.ctrlKey && !e.altKey && !e.metaKey) this.typeAhead(e);
    }
  }

  typeAhead(e) {
    const rows = this.visibleRows();
    const start = rows.indexOf(this.primary?.row) + 1;
    const ch = e.key.toLowerCase();
    const order = [...rows.slice(start), ...rows.slice(0, start)];
    const hit = order.find((r) => r._n.d.label.replace(/^.*?\./, (m) => (r._n.d.schema ? '' : m)).toLowerCase().startsWith(ch));
    if (hit) { this.select(hit._n); e.preventDefault(); }
  }

  async renameSelected() {
    const sel = this.getSelection();
    if (sel) await renameObject(sel);
  }

  async deleteSelected() {
    const sels = this.getSelections();
    if (sels.length) await deleteObjects(sels);
  }
}

export { buildMenu };
