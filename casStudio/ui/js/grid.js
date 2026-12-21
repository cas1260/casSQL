// Grade de resultados do casStudio (somente leitura, virtualizada) + funções puras de exportação/texto.
// Contrato: casStudio/README.md (DataGrid). Dono: agente QUERY. Não toca o DOM ao carregar (testes em Node).
import { studio } from './studio.js';
import { qn, sqlLiteral, formatSqlMessage } from './sql.js';

// ui.js usa `document` ao carregar: só no navegador.
const UI = typeof document !== 'undefined' ? await import('./ui.js') : null;

export const NULL_COLUMN = '(Nenhum nome de coluna)';
const NUMERIC_RE = /^(tinyint|smallint|int|bigint|decimal|numeric|float|real|money|smallmoney)\b/i;
const colName = (c) => (typeof c === 'string' ? c : c?.name ?? '');
const colType = (c) => (typeof c === 'string' ? '' : c?.type ?? '');
export const isNumericType = (t) => NUMERIC_RE.test(String(t || ''));

// ---------------------------------------------------------------------------------------------
// Funções puras
// ---------------------------------------------------------------------------------------------
export function csvField(v, delimiter = ',', nullText = '') {
  if (v == null) return nullText;
  const s = String(v);
  return s.includes(delimiter) || /["\r\n]/.test(s) ? '"' + s.replace(/"/g, '""') + '"' : s;
}

/** CSV (RFC 4180): aspas só quando preciso, aspas duplicadas, NULL = vazio, linhas CRLF. */
export function toCsv(columns, rows, opts = {}) {
  const { headers = true, delimiter = ',', eol = '\r\n', nullText = '' } = opts;
  const out = [];
  if (headers) out.push(columns.map((c) => csvField(colName(c), delimiter)).join(delimiter));
  for (const r of rows) out.push(columns.map((_, j) => csvField(r[j], delimiter, nullText)).join(delimiter));
  return out.length ? out.join(eol) + eol : '';
}

/** TSV para a área de transferência (como o SSMS: NULL → "NULL"). Só usa aspas se houver tab/quebra de linha. */
export function toTsv(columns, rows, opts = {}) {
  const { headers = false, nullText = 'NULL' } = opts;
  const f = (v) => {
    if (v == null) return nullText;
    const s = String(v);
    return /[\t\r\n]/.test(s) || s.startsWith('"') ? '"' + s.replace(/"/g, '""') + '"' : s;
  };
  const out = [];
  if (headers) out.push(columns.map((c) => f(colName(c))).join('\t'));
  for (const r of rows) out.push(columns.map((_, j) => f(r[j])).join('\t'));
  return out.join('\r\n');
}

function jsonValue(v, type) {
  if (v == null) return null;
  const t = String(type || '').toLowerCase();
  if (t === 'bit') return v === '1' || v === 1 || v === true;
  // número só se a conversão não perder precisão (bigint/decimal grandes ficam como texto)
  if (isNumericType(t) && /^-?\d+(\.\d+)?([eE][-+]?\d+)?$/.test(v)) {
    const n = Number(v);
    if (Number.isFinite(n) && Math.abs(n) <= Number.MAX_SAFE_INTEGER && Number(String(n)) === n && String(n) === String(v).replace(/^(-?)0+(?=\d)/, '$1')) return n;
  }
  return String(v);
}

/** JSON: array de objetos {coluna: valor}; nomes repetidos/vazios recebem sufixo. */
export function toJson(columns, rows) {
  const used = new Set();
  const names = columns.map((c, j) => {
    let n = colName(c) || `coluna${j + 1}`, k = 2;
    const base = n;
    while (used.has(n)) n = `${base}_${k++}`;
    used.add(n);
    return n;
  });
  const list = rows.map((r) => {
    const o = {};
    names.forEach((n, j) => { o[n] = jsonValue(r[j], colType(columns[j])); });
    return o;
  });
  return JSON.stringify(list, null, 2);
}

/** Instruções INSERT (até 1000 linhas por instrução, limite do T-SQL). table já deve vir citada. */
export function toInserts(columns, rows, table = '[Resultados]') {
  if (!columns.length) return '';
  const cols = columns.map((c, j) => qn(colName(c) || `coluna${j + 1}`)).join(', ');
  const out = [];
  for (let i = 0; i < rows.length; i += 1000) {
    const chunk = rows.slice(i, i + 1000).map((r) => '(' + columns.map((c, j) => sqlLiteral(r[j], colType(c))).join(', ') + ')');
    out.push(`INSERT INTO ${table} (${cols}) VALUES\n${chunk.join(',\n')};`);
  }
  return out.join('\n\n') + (out.length ? '\n' : '');
}

/** Serializa para o formato escolhido pela extensão do arquivo: csv | txt | json | sql. */
export function serializeResults(ext, columns, rows, opts = {}) {
  switch (String(ext || 'csv').toLowerCase()) {
    case 'txt': case 'tsv': return toTsv(columns, rows, { headers: opts.headers !== false, nullText: '' }) + '\r\n';
    case 'json': return toJson(columns, rows) + '\n';
    case 'sql': return toInserts(columns, rows, opts.table || '[Resultados]');
    default: return '\ufeff' + toCsv(columns, rows, { headers: opts.headers !== false });
  }
}

/** Texto de exibição de uma célula: uma linha só, limitado a `maxChars`. */
export function displayText(v, maxChars = 1000) {
  if (v == null) return 'NULL';
  let s = String(v);
  const cut = s.length > maxChars;
  if (cut) s = s.slice(0, maxChars);
  s = s.replace(/[\r\n\t]+/g, ' ');
  return cut ? s + '…' : s;
}

/** Larguras automáticas (px) pelas primeiras `sample` linhas. measure(texto) → px (padrão: nº de caracteres × charW). */
export function measureWidths(columns, rows, opts = {}) {
  const { sample = 200, min = 40, max = 400, charW = 7, pad = 16, headerPad = 22 } = opts;
  const m = opts.measure || ((s) => s.length * charW);
  const n = Math.min(rows.length, sample);
  return columns.map((c, j) => {
    let w = m(colName(c) || NULL_COLUMN) + headerPad;
    for (let i = 0; i < n; i++) {
      const cw = m(displayText(rows[i][j], 120)) + pad;
      if (cw > w) w = cw;
    }
    return Math.max(min, Math.min(max, Math.round(w)));
  });
}

/** Ordem de resultados e mensagens (a API entrega as duas listas separadas). Cada result set vem antes de:
 *  1) a mensagem "(N linhas afetadas)" de mesmo N e lote (a seguinte, em ordem); senão
 *  2) a mensagem de índice `afterMsg` (quantas mensagens já tinham chegado quando o result set apareceu); senão
 *  3) a primeira mensagem de lote posterior. → [{result:i}|{message:i}] */
export function interleave(results, messages) {
  const before = [];
  let lastMatch = -1, prev = 0;
  results.forEach((r, k) => {
    const rows = r.rows?.length ?? 0;
    let at = -1;
    const from = Math.max(lastMatch + 1, Number.isInteger(r.afterMsg) ? r.afterMsg : 0);
    for (let mi = from; mi < messages.length; mi++) {
      const m = messages[mi];
      if ((m.batch ?? 0) > (r.batch ?? 0)) break;
      if (m.kind === 'rows' && (m.batch ?? 0) === (r.batch ?? 0) && (m.number === rows || (r.truncated && m.number > rows))) { at = mi; break; }
    }
    if (at >= 0) lastMatch = at;
    else if (Number.isInteger(r.afterMsg)) at = Math.min(r.afterMsg, messages.length);
    else {
      at = messages.findIndex((m) => (m.batch ?? 0) > (r.batch ?? 0));
      if (at < 0) at = messages.length;
    }
    prev = Math.max(prev, at);
    before[k] = prev;
  });
  const items = [];
  let k = 0;
  for (let mi = 0; mi <= messages.length; mi++) {
    while (k < results.length && before[k] <= mi) items.push({ result: k++ });
    if (mi < messages.length) items.push({ message: mi });
  }
  return items;
}

const DELIMS = { tab: '\t', comma: ',', space: ' ' };

/** Saída do modo Texto (como o SSMS): cabeçalho + traços + linhas alinhadas, "(N linhas afetadas)" e mensagens na ordem.
 *  opts: {headers=true, maxChars=256, delimiter:'column'|'tab'|'comma'|'space'|'custom', customDelimiter, timeline,
 *  alignNumbers=false}. timeline = [{result:i}|{message:i}] (ordem de chegada real, se conhecida). */
export function formatTextResults(results, messages, opts = {}) {
  const { headers = true, maxChars = 256, delimiter = 'column', alignNumbers = false } = opts;
  const sep = delimiter === 'custom' ? (opts.customDelimiter ?? '|') : DELIMS[delimiter];
  const items = opts.timeline || interleave(results, messages);
  const lines = [];
  const cell = (v) => (v == null ? 'NULL' : displayText(v, maxChars).replace(/…$/, ''));
  for (const it of items) {
    if (it.message != null) {
      const m = messages[it.message];
      if (!m) continue;
      lines.push(m.kind === 'error' ? formatSqlMessage(m) : m.text);
      if (m.kind === 'rows') lines.push('');
      continue;
    }
    const r = results[it.result];
    if (!r || !r.columns?.length) continue;
    const names = r.columns.map((c) => colName(c) || NULL_COLUMN);
    if (sep != null) {
      if (headers) lines.push(names.join(sep));
      for (const row of r.rows) lines.push(r.columns.map((_, j) => cell(row[j])).join(sep));
    } else {
      const strs = r.rows.map((row) => r.columns.map((_, j) => cell(row[j])));
      const w = names.map((n, j) => {
        let x = headers ? n.length : 1;
        for (const s of strs) if (s[j].length > x) x = s[j].length;
        return x;
      });
      const right = r.columns.map((c) => alignNumbers && isNumericType(colType(c)));
      const pad = (s, j) => (right[j] ? s.padStart(w[j]) : s.padEnd(w[j]));
      if (headers) {
        lines.push(names.map((n, j) => n.padEnd(w[j])).join(' '));
        lines.push(w.map((x) => '-'.repeat(x)).join(' '));
      }
      for (const s of strs) lines.push(s.map((x, j) => pad(x, j)).join(' '));
    }
    lines.push('');
  }
  return lines.join('\n');
}

// ---------------------------------------------------------------------------------------------
// DataGrid
// ---------------------------------------------------------------------------------------------
const esc = (s) => s.replace(/[&<>"]/g, (c) => (c === '&' ? '&amp;' : c === '<' ? '&lt;' : c === '>' ? '&gt;' : '&quot;'));
const ALL = Infinity;

export class DataGrid {
  constructor(container, opts = {}) {
    this.opts = { rowNumbers: true, maxChars: 65535, copyWithHeaders: false, includeHeaders: true, fontSize: 12, ...opts };
    this.columns = [];
    this.rows = [];
    this.widths = [];
    this.xs = [];
    this.totalW = 0;
    this.sel = [];
    this.anchor = null;
    this.cursor = null;
    this.resized = new Set();
    this.rnW = 0;
    this._raf = 0;
    this._destroyed = false;

    this.head = document.createElement('div');
    this.head.className = 'qg-head';
    this.headInner = document.createElement('div');
    this.headInner.className = 'qg-head-inner';
    this.head.append(this.headInner);
    this.body = document.createElement('div');
    this.body.className = 'qg-body';
    this.sizer = document.createElement('div');
    this.sizer.className = 'qg-sizer';
    this.body.append(this.sizer);
    this.root = document.createElement('div');
    this.root.className = 'qg-root';
    this.root.tabIndex = 0;
    this.root.append(this.head, this.body);
    container.append(this.root);
    this.container = container;
    this.applyFont();

    this.body.addEventListener('scroll', () => { this.head.scrollLeft = this.body.scrollLeft; this.schedule(); }, { passive: true });
    this.body.addEventListener('mousedown', (e) => this.onBodyDown(e));
    this.body.addEventListener('dblclick', (e) => this.onDbl(e));
    this.body.addEventListener('contextmenu', (e) => this.onContext(e));
    this.head.addEventListener('mousedown', (e) => this.onHeadDown(e));
    this.head.addEventListener('dblclick', (e) => this.onHeadDbl(e));
    this.head.addEventListener('contextmenu', (e) => this.onContext(e));
    this.root.addEventListener('keydown', (e) => this.onKey(e));
    this.ro = new ResizeObserver(() => { this.insetHead(); this.schedule(); });
    this.ro.observe(this.root);
  }

  // ---- dados -----------------------------------------------------------------------------
  setData(columns, rows) {
    this.columns = columns.map((c) => (typeof c === 'string' ? { name: c } : { ...c }));
    this.rows = rows || [];
    this.sel = [];
    this.anchor = this.cursor = null;
    this.resized.clear();
    this.autoWidths(true);
    this.body.scrollTop = this.body.scrollLeft = 0;
    this.layout();
    this.buildHeader();
    this.render();
  }

  appendRows(rows) {
    if (!rows?.length) return;
    const before = this.rows.length;
    for (let i = 0; i < rows.length; i++) this.rows.push(rows[i]);
    if (before < 200) this.autoWidths(false);
    const rn = this.rnWidth();
    if (rn !== this.rnW || before < 200) this.layout(); else this.sizer.style.height = this.rows.length * this.rowH + 'px';
    this.schedule();
  }

  get rowCount() { return this.rows.length; }

  setFontSize(px) { this.opts.fontSize = px; this.applyFont(); this.layout(); this.render(); }
  setOptions(o) { Object.assign(this.opts, o); if (o.fontSize) this.setFontSize(o.fontSize); else this.schedule(); }
  focus() { this.root.focus({ preventScroll: true }); }
  resize() { this.insetHead(); this.render(); }

  destroy() {
    this._destroyed = true;
    cancelAnimationFrame(this._raf);
    this.ro.disconnect();
    this.root.remove();
  }

  // ---- layout ----------------------------------------------------------------------------
  applyFont() {
    this.rowH = Math.max(18, Math.round(this.opts.fontSize * 1.6));
    this.root.style.setProperty('--qg-font', this.opts.fontSize + 'px');
    this.root.style.setProperty('--qg-rowh', this.rowH + 'px');
  }

  rnWidth() { return this.opts.rowNumbers ? Math.max(34, String(this.rows.length).length * 8 + 18) : 0; }

  measurer() {
    if (!this._ctx) this._ctx = document.createElement('canvas').getContext('2d');
    this._ctx.font = `${this.opts.fontSize}px ${getComputedStyle(this.root).fontFamily}`;
    return (s) => this._ctx.measureText(s).width;
  }

  autoWidths(force) {
    const w = measureWidths(this.columns, this.rows, { measure: this.measurer(), sample: 200 });
    this.columns.forEach((c, j) => {
      if (this.resized.has(j)) return;
      if (c.width && force) this.widths[j] = c.width; else if (!c.width) this.widths[j] = w[j];
    });
    this.widths.length = this.columns.length;
  }

  layout() {
    this.rnW = this.rnWidth();
    let x = this.rnW;
    this.xs = this.widths.map((w) => { const p = x; x += w; return p; });
    this.totalW = x;
    this.sizer.style.width = x + 'px';
    this.sizer.style.height = this.rows.length * this.rowH + 'px';
    this.headInner.style.width = x + 'px';
    this.buildHeader();
    this.insetHead();
  }

  insetHead() { this.head.style.right = this.body.offsetWidth - this.body.clientWidth + 'px'; }

  buildHeader() {
    const parts = [`<div class="qg-corner" style="width:${this.rnW}px"></div>`];
    this.columns.forEach((c, j) => {
      parts.push(`<div class="qg-h" data-c="${j}" style="left:${this.xs[j]}px;width:${this.widths[j]}px" title="${esc(c.type || '')}">`
        + `<span>${esc(c.name || NULL_COLUMN)}</span><i class="qg-rs" data-c="${j}"></i></div>`);
    });
    this.headInner.innerHTML = parts.join('');
    this.head.scrollLeft = this.body.scrollLeft;
  }

  schedule() {
    if (this._raf || this._destroyed) return;
    this._raf = requestAnimationFrame(() => { this._raf = 0; if (!this._destroyed) this.render(); });
  }

  colAt(x) {
    let lo = 0, hi = this.xs.length - 1;
    if (hi < 0 || x < this.rnW) return 0;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.xs[mid] <= x) lo = mid; else hi = mid - 1;
    }
    return lo;
  }

  isSel(r, c) {
    for (const s of this.sel) if (r >= s.r1 && r <= s.r2 && c >= s.c1 && c <= s.c2) return true;
    return false;
  }

  render() {
    const n = this.rows.length, nc = this.columns.length, rh = this.rowH;
    const top = this.body.scrollTop, left = this.body.scrollLeft;
    const vh = this.body.clientHeight, vw = this.body.clientWidth;
    const r0 = Math.max(0, Math.floor(top / rh) - 2), r1 = Math.min(n - 1, Math.ceil((top + vh) / rh) + 2);
    let c0 = this.colAt(left), c1 = c0;
    while (c1 < nc - 1 && this.xs[c1 + 1] < left + vw) c1++;
    c0 = Math.max(0, c0 - 1); c1 = Math.min(nc - 1, c1 + 1);
    const maxDisp = Math.min(this.opts.maxChars || 1000, 1000);
    const html = [];
    for (let r = r0; r <= r1; r++) {
      const row = this.rows[r];
      const cur = this.cursor && this.cursor.r === r;
      html.push(`<div class="qg-r${r & 1 ? ' odd' : ''}" style="top:${r * rh}px;width:${this.totalW}px"><div class="qg-rn${this.isSel(r, -1) ? ' sel' : ''}" data-r="${r}" style="width:${this.rnW}px">${r + 1}</div>`);
      for (let c = c0; c <= c1; c++) {
        const v = row[c];
        const w = this.widths[c];
        const col = this.columns[c];
        let cls = 'qg-c';
        if (v == null) cls += ' null';
        else if (isNumericType(col.type)) cls += ' num';
        if (v != null && col.type === 'xml') cls += ' xml';
        if (this.isSel(r, c)) cls += ' sel';
        if (cur && this.cursor.c === c) cls += ' cur';
        const long = v != null && (v.length * 6.5 > w - 12 || /[\r\n]/.test(v));
        html.push(`<div class="${cls}" data-r="${r}" data-c="${c}" style="left:${this.xs[c]}px;width:${w}px"${long ? ` title="${esc(String(v).slice(0, 1500))}"` : ''}>${esc(displayText(v, maxDisp))}</div>`);
      }
      html.push('</div>');
    }
    this.sizer.innerHTML = html.join('');
    if (!n && nc) this.sizer.style.minHeight = '1px';
  }

  scrollTo(r, c) {
    const rh = this.rowH, b = this.body;
    if (r != null) {
      if (r * rh < b.scrollTop) b.scrollTop = r * rh;
      else if ((r + 1) * rh > b.scrollTop + b.clientHeight) b.scrollTop = (r + 1) * rh - b.clientHeight;
    }
    if (c != null && this.xs[c] != null) {
      if (this.xs[c] - this.rnW < b.scrollLeft) b.scrollLeft = this.xs[c] - this.rnW;
      else if (this.xs[c] + this.widths[c] > b.scrollLeft + b.clientWidth) b.scrollLeft = this.xs[c] + this.widths[c] - b.clientWidth;
    }
  }

  // ---- seleção ---------------------------------------------------------------------------
  norm(a, b) {
    return { r1: Math.min(a.r, b.r), r2: Math.max(a.r, b.r), c1: Math.min(a.c, b.c), c2: Math.max(a.c, b.c) };
  }

  select(rect, add = false) {
    if (add) this.sel.push(rect); else this.sel = [rect];
    this.fireSelect();
    this.schedule();
  }

  /** Estende a última faixa de anchor até target ({r,c}, c pode ser ALL/-1 para linha inteira). */
  extend(target) {
    if (!this.anchor) this.anchor = target;
    const rect = this.norm(this.anchor, target);
    if (this.sel.length) this.sel[this.sel.length - 1] = rect; else this.sel.push(rect);
    this.cursor = target.c >= 0 && target.r >= 0 ? { r: target.r, c: target.c } : this.cursor;
    this.fireSelect();
    this.schedule();
  }

  selectAll() {
    this.sel = [{ r1: 0, r2: ALL, c1: 0, c2: ALL }];
    this.anchor = { r: 0, c: 0 };
    this.cursor = this.cursor || { r: 0, c: 0 };
    this.fireSelect();
    this.schedule();
  }

  fireSelect() {
    if (!this.opts.onSelect) return;
    clearTimeout(this._selT);
    this._selT = setTimeout(() => this.opts.onSelect(this.getSelection()), 0);
  }

  /** → {rows:[i], cols:[j]} (união das faixas, ordenados). */
  getSelection() {
    const rows = new Set(), cols = new Set();
    const n = this.rows.length, nc = this.columns.length;
    for (const s of this.sel) {
      for (let r = Math.max(0, s.r1); r <= Math.min(n - 1, s.r2); r++) rows.add(r);
      for (let c = Math.max(0, s.c1); c <= Math.min(nc - 1, s.c2); c++) cols.add(c);
    }
    const asc = (a, b) => a - b;
    return { rows: [...rows].sort(asc), cols: [...cols].sort(asc) };
  }

  selectedRowObjects() {
    const { rows, cols } = this.getSelection();
    return rows.map((r) => {
      const o = {};
      for (const c of cols) o[this.columns[c].name || NULL_COLUMN] = this.rows[r][c];
      return o;
    });
  }

  selectionText(withHeaders) {
    const { rows, cols } = this.getSelection();
    if (!rows.length || !cols.length) return '';
    const sub = rows.map((r) => cols.map((c) => (this.isSel(r, c) ? this.rows[r][c] : '')));
    return toTsv(cols.map((c) => this.columns[c]), sub, { headers: !!withHeaders });
  }

  async copySelection(withHeaders = this.opts.copyWithHeaders) {
    const t = this.selectionText(withHeaders);
    if (t) await UI.copyText(t);
    return t;
  }

  // ---- mouse -----------------------------------------------------------------------------
  cellOf(e) {
    const el = e.target.closest?.('.qg-c');
    return el ? { r: +el.dataset.r, c: +el.dataset.c } : null;
  }

  locate(e) {
    const b = this.body.getBoundingClientRect();
    const x = e.clientX - b.left + this.body.scrollLeft, y = e.clientY - b.top + this.body.scrollTop;
    return {
      r: Math.max(0, Math.min(this.rows.length - 1, Math.floor(y / this.rowH))),
      c: Math.max(0, Math.min(this.columns.length - 1, this.colAt(x))),
    };
  }

  onBodyDown(e) {
    if (e.button === 2) return;
    this.root.focus({ preventScroll: true });
    const rn = e.target.closest('.qg-rn');
    const cell = this.cellOf(e);
    const target = rn ? { r: +rn.dataset.r, c: ALL } : cell;
    if (!target) return;
    e.preventDefault();
    const rowMode = !!rn;
    if (e.shiftKey && this.anchor) {
      this.extend(rowMode ? { r: target.r, c: ALL } : target);
      if (rowMode) this.sel[this.sel.length - 1].c1 = 0;
    } else {
      const c = rowMode ? 0 : target.c;
      this.anchor = { r: target.r, c };
      this.cursor = { r: target.r, c };
      this.select(rowMode ? { r1: target.r, r2: target.r, c1: 0, c2: ALL } : { r1: target.r, r2: target.r, c1: c, c2: c }, e.ctrlKey || e.metaKey);
    }
    const startCell = cell, startPos = { x: e.clientX, y: e.clientY };
    let moved = false;
    const stopAuto = () => clearInterval(this._auto);
    let lastEv = e;
    const apply = (ev) => {
      const p = this.locate(ev);
      if (rowMode) { this.sel[this.sel.length - 1] = { r1: Math.min(this.anchor.r, p.r), r2: Math.max(this.anchor.r, p.r), c1: 0, c2: ALL }; this.schedule(); }
      else this.extend(p);
    };
    const move = (ev) => {
      lastEv = ev;
      if (!moved && Math.abs(ev.clientX - startPos.x) + Math.abs(ev.clientY - startPos.y) < 4) return;
      moved = true;
      apply(ev);
      const b = this.body.getBoundingClientRect();
      const dy = ev.clientY < b.top ? ev.clientY - b.top : ev.clientY > b.bottom ? ev.clientY - b.bottom : 0;
      const dx = ev.clientX < b.left ? ev.clientX - b.left : ev.clientX > b.right ? ev.clientX - b.right : 0;
      stopAuto();
      if (dx || dy) this._auto = setInterval(() => { this.body.scrollTop += dy / 2; this.body.scrollLeft += dx / 2; apply(lastEv); }, 40);
    };
    const up = () => {
      stopAuto();
      removeEventListener('mousemove', move);
      removeEventListener('mouseup', up);
      if (!moved && startCell && !e.shiftKey && !e.ctrlKey && !e.metaKey && this.columns[startCell.c]?.type === 'xml' && this.rows[startCell.r][startCell.c] != null) {
        this.openXml(startCell.r, startCell.c);
      }
    };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  }

  onDbl(e) {
    const c = this.cellOf(e);
    if (c) this.opts.onDblClick?.(c.r, c.c);
  }

  onHeadDown(e) {
    if (e.button === 2) return;
    this.root.focus({ preventScroll: true });
    const rs = e.target.closest('.qg-rs');
    if (rs) return this.startResize(e, +rs.dataset.c);
    if (e.target.closest('.qg-corner')) { e.preventDefault(); this.selectAll(); return; }
    const h = e.target.closest('.qg-h');
    if (!h) return;
    e.preventDefault();
    const c = +h.dataset.c;
    if (e.shiftKey && this.anchor) {
      this.sel[this.sel.length ? this.sel.length - 1 : 0] = { r1: 0, r2: ALL, c1: Math.min(this.anchor.c, c), c2: Math.max(this.anchor.c, c) };
      this.schedule();
    } else {
      this.anchor = { r: 0, c };
      this.cursor = { r: 0, c };
      this.select({ r1: 0, r2: ALL, c1: c, c2: c }, e.ctrlKey || e.metaKey);
    }
  }

  startResize(e, j) {
    e.preventDefault();
    e.stopPropagation();
    const x0 = e.clientX, w0 = this.widths[j];
    const move = (ev) => {
      this.widths[j] = Math.max(30, w0 + ev.clientX - x0);
      this.resized.add(j);
      this.layout();
      this.render();
    };
    const up = () => { removeEventListener('mousemove', move); removeEventListener('mouseup', up); document.body.classList.remove('qg-resizing'); };
    document.body.classList.add('qg-resizing');
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  }

  onHeadDbl(e) {
    const rs = e.target.closest('.qg-rs');
    if (!rs) return;
    const j = +rs.dataset.c;
    const w = measureWidths([this.columns[j]], this.rows.slice(0, 5000).map((r) => [r[j]]), { measure: this.measurer(), sample: 5000, max: 1200 });
    this.widths[j] = w[0];
    this.resized.add(j);
    this.layout();
    this.render();
  }

  onContext(e) {
    e.preventDefault();
    const cell = this.cellOf(e);
    if (cell && !this.isSel(cell.r, cell.c)) {
      this.anchor = this.cursor = { r: cell.r, c: cell.c };
      this.select({ r1: cell.r, r2: cell.r, c1: cell.c, c2: cell.c });
    }
    const extra = this.opts.onContextMenu?.(e, { row: cell?.r ?? -1, col: cell?.c ?? -1 });
    if (extra === true) return;
    const items = [
      { text: 'Copiar', icon: 'copy', shortcut: 'Ctrl+C', onClick: () => this.copySelection(false) },
      { text: 'Copiar com Cabeçalhos', onClick: () => this.copySelection(true) },
      { text: 'Selecionar Tudo', shortcut: 'Ctrl+A', onClick: () => this.selectAll() },
      '-',
      { text: 'Salvar Resultados Como...', icon: 'save', onClick: () => this.saveResults() },
      ...(Array.isArray(extra) && extra.length ? ['-', ...extra] : []),
    ];
    UI.contextMenu(e, items);
  }

  // ---- teclado ---------------------------------------------------------------------------
  onKey(e) {
    const ctrl = e.ctrlKey || e.metaKey;
    const n = this.rows.length, nc = this.columns.length;
    if (!n || !nc) return;
    if (ctrl && e.key.toLowerCase() === 'a') { e.preventDefault(); this.selectAll(); return; }
    if (ctrl && e.key.toLowerCase() === 'c') { e.preventDefault(); this.copySelection(e.shiftKey ? true : this.opts.copyWithHeaders).catch(() => {}); return; }
    const cur = this.cursor || { r: 0, c: 0 };
    const page = Math.max(1, Math.floor(this.body.clientHeight / this.rowH) - 1);
    let { r, c } = cur;
    switch (e.key) {
      case 'ArrowUp': r--; break;
      case 'ArrowDown': r++; break;
      case 'ArrowLeft': c--; break;
      case 'ArrowRight': c++; break;
      case 'PageUp': r -= page; break;
      case 'PageDown': r += page; break;
      case 'Home': c = 0; if (ctrl) r = 0; break;
      case 'End': c = nc - 1; if (ctrl) r = n - 1; break;
      default: return;
    }
    e.preventDefault();
    r = Math.max(0, Math.min(n - 1, r));
    c = Math.max(0, Math.min(nc - 1, c));
    if (e.shiftKey) {
      if (!this.anchor) this.anchor = { ...cur };
      this.cursor = { r, c };
      this.extend({ r, c });
    } else {
      this.anchor = { r, c };
      this.cursor = { r, c };
      this.select({ r1: r, r2: r, c1: c, c2: c });
    }
    this.scrollTo(r, c);
    this.schedule();
  }

  // ---- XML / salvar ----------------------------------------------------------------------
  async openXml(r, c) {
    const text = this.rows[r][c];
    XML_COUNTER.n++;
    const n = XML_COUNTER.n;
    await studio.openDocument({
      id: 'xml-result:' + n, title: `XMLResultado${n}.xml`, icon: 'file',
      render: async (el) => {
        el.style.cssText = 'height:100%;display:flex;flex-direction:column';
        try {
          const { createEditor } = await import('./editor.js');
          const host = document.createElement('div');
          host.style.cssText = 'flex:1;min-height:0';
          el.append(host);
          createEditor(host, { value: text, language: 'text', readOnly: false });
        } catch {
          const ta = document.createElement('textarea');
          ta.style.cssText = 'flex:1;width:100%;font-family:var(--font-mono)';
          ta.value = text;
          el.append(ta);
        }
      },
    });
  }

  async saveResults() {
    const path = await studio.saveFileDialog({
      title: 'Salvar Resultados da Grade', defaultName: 'Resultados.csv',
      filters: [['CSV (separado por vírgulas)', '.csv'], ['Texto (separado por tabulações)', '.txt'], ['JSON', '.json'], ['Instruções INSERT', '.sql']],
    });
    if (!path) return null;
    const m = /\.([A-Za-z0-9]+)$/.exec(path);
    const ext = (m ? m[1] : 'csv').toLowerCase();
    const target = m ? path : path + '.csv';
    const o = { headers: this.opts.includeHeaders !== false };
    if (ext === 'sql') {
      const t = await UI.promptBox('Nome da tabela de destino (esquema.tabela):', 'dbo.Resultados', 'Gerar INSERT');
      if (t == null) return null;
      o.table = t.split('.').map((p) => qn(p.trim().replace(/^\[|\]$/g, ''))).join('.');
    }
    await studio.writeFile(target, serializeResults(ext, this.columns, this.rows, o));
    UI.toast(`Resultados salvos em ${target}`, 'ok');
    return target;
  }
}

const XML_COUNTER = { n: 0 };
