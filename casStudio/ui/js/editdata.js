// Edição de dados (SSMS "Editar as N Linhas Superiores") e "Selecionar as N Linhas Superiores".
// Contrato (README): editTopRows(server, db, obj, top) · selectTopRows(server, db, obj, top). T-SQL em editdata-sql.js.
import { studio } from './studio.js';
import { qn, q2, typeFamily } from './sql.js';
import { loadColumns } from './scripting-meta.js';
import { selectTopSql } from './scripting-obj.js';
import * as ED from './editdata-sql.js';

const { h, icon, toolbar, confirmBox, alertBox, showError, toast, showDialog, clear, contextMenu } =
  typeof document !== 'undefined' ? await import('./ui.js') : {};
const ROW_H = 21;

export function hasOriginalSource(sql, originalSql, resultCount) {
  return sql === originalSql && resultCount === 1;
}

/** Abre uma consulta com SELECT TOP (N) e a executa. */
export async function selectTopRows(server, db, obj, top = 1000) {
  const cols = await loadColumns(server, db, obj.schema || 'dbo', obj.name);
  if (!cols.length) throw new Error(`${q2(obj.schema, obj.name)} não tem colunas.`);
  const text = selectTopSql(db, obj.schema || 'dbo', obj.name, cols, Number(top) || 1000);
  return studio.openQuery({ server, db, text, execute: true });
}

async function primaryKey(server, db, schema, name) {
  const rows = await studio.query(server, `SELECT c.name FROM sys.indexes i JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE i.object_id = OBJECT_ID(N'${q2(schema, name).replace(/'/g, "''")}') AND i.is_primary_key = 1 ORDER BY ic.key_ordinal`, { db });
  return rows.map((r) => r.name);
}

export async function editTopRows(server, db, obj, top = 200) {
  const schema = obj.schema || 'dbo', name = obj.name;
  let cols, pk;
  try {
    cols = await loadColumns(server, db, schema, name);
    if (!cols.length) throw new Error(`${q2(schema, name)} não tem colunas.`);
    cols.forEach((c) => { c.readonly = ED.isReadOnlyCol(c); c.big = ED.isBigCol(c); c.lob = c.big; });
    pk = await primaryKey(server, db, schema, name);
  } catch (e) { return showError(e, 'Editar Linhas'); }

  const originalSql = `SELECT TOP (${Number(top) || 200}) ${cols.map((c) => qn(c.name)).join(', ')}\nFROM ${q2(schema, name)}`;
  const state = {
    rows: [], // {orig:[], row:[], kind:'clean'|'edit'|'new', touched:Set}
    cur: { r: 0, c: 0 }, editing: null, sel: new Set([0]), readOnly: true, loading: false,
    sql: originalSql,
    mapping: cols.map((_, i) => i), fullCols: cols,
  };
  let doc;
  const title = `${server.name || server.host || ''}.${db} - ${q2(schema, name).replace(/\[|\]/g, '')}`;

  // ---- DOM ----
  const wrap = h('div', { class: 'dsg-ed-wrap', tabIndex: 0 });
  const table = h('table', { class: 'dsg-ed-table' });
  const colgroup = h('colgroup');
  const thead = h('thead');
  const tbody = h('tbody');
  table.append(colgroup, thead, tbody);
  wrap.append(table);
  const sqlBox = h('textarea', { class: 'dsg-ed-sql', value: state.sql, spellcheck: false, hidden: true,
    onkeydown: (e) => { if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'r') { e.preventDefault(); reload(); } } });
  const sqlMsg = h('div', { class: 'dsg-qd-msg', hidden: true });
  const navIn = h('input', { class: 'inp', value: '1', onchange: () => goTo(Number(navIn.value) - 1) });
  const navTotal = h('span', null, 'de 0');
  const nav = h('div', { class: 'dsg-nav' },
    h('button', { class: 'btn', title: 'Primeira linha', onclick: () => goTo(0) }, '◀◀'),
    h('button', { class: 'btn', title: 'Linha anterior', onclick: () => goTo(state.cur.r - 1) }, '◀'),
    navIn, navTotal,
    h('button', { class: 'btn', title: 'Próxima linha', onclick: () => goTo(state.cur.r + 1) }, '▶'),
    h('button', { class: 'btn', title: 'Última linha', onclick: () => goTo(dataCount() - 1) }, '▶▶'),
    h('button', { class: 'btn', title: 'Nova linha', onclick: () => goTo(state.rows.length) }, '▶*'),
    h('span', { class: 'hint' }, ''));
  const hint = nav.lastChild;

  const dataCount = () => state.rows.length;
  const totalRows = () => state.rows.length + (state.readOnly ? 0 : 1);

  const rsText = (i) => {
    const r = state.rows[i];
    if (!r) return '*';
    if (i === state.cur.r) return r.kind === 'clean' ? '▶' : '✎';
    return r.kind === 'clean' ? '' : '✎';
  };

  // ---- virtualização simples ----
  let first = 0, last = 0;
  function layoutCols() {
    clear(colgroup); clear(thead);
    colgroup.append(h('col', { style: 'width:26px' }));
    const tr = h('tr', null, h('th', { class: 'rs' }));
    state.fullCols.forEach((c) => {
      const w = typeFamily(c.type) === 'string' ? 160 : typeFamily(c.type) === 'datetime' ? 160 : typeFamily(c.type) === 'guid' ? 290 : 110;
      colgroup.append(h('col', { style: `width:${Math.max(w, c.name.length * 8 + 24)}px` }));
      tr.append(h('th', { title: `${c.name} (${c.type}${c.nullable ? ', nulo' : ', não nulo'})` }, c.name));
    });
    thead.append(tr);
    table.style.width = [...colgroup.children].reduce((s, c) => s + parseInt(c.style.width), 0) + 'px';
  }

  function cellClass(c, v) {
    return (v == null ? 'null ' : '') + (c.readonly ? 'ro ' : '') + (['int', 'decimal', 'float'].includes(typeFamily(c.type)) ? 'num ' : '');
  }

  function renderRow(i) {
    const rec = state.rows[i];
    const tr = h('tr', { class: rec?.kind === 'edit' || rec?.kind === 'new' ? 'edit' : '', 'data-r': i });
    const rs = h('td', { class: 'rs', onmousedown: (e) => { selectRow(i, e); } }, rsText(i));
    tr.append(rs);
    state.fullCols.forEach((c, j) => {
      const v = rec ? rec.row[j] : null;
      const td = h('td', { class: cellClass(c, rec ? v : 1) + (!rec && !c.readonly ? '' : '') + (state.cur.r === i && state.cur.c === j ? ' cur' : ''), 'data-r': i, 'data-c': j,
        title: rec && v != null && String(v).length > 40 ? String(v).slice(0, 500) : null });
      if (rec && state.editing && state.editing.r === i && state.editing.c === j) fillEditor(td, c, i, j);
      else if (rec && typeFamily(c.type) === 'bit' && v != null) td.append(h('input', { type: 'checkbox', checked: v === '1', disabled: c.readonly || state.readOnly, onmousedown: (e) => e.stopPropagation(),
        onchange: (e) => { setCell(i, j, e.target.checked ? '1' : '0'); } }));
      else td.textContent = !rec ? (c.readonly ? '' : '') : ED.displayValue(v);
      td.addEventListener('mousedown', (e) => cellDown(e, i, j));
      tr.append(td);
    });
    return tr;
  }

  function render() {
    const vh = wrap.clientHeight || 400;
    const total = totalRows();
    first = Math.max(0, Math.floor(wrap.scrollTop / ROW_H) - 8);
    last = Math.min(total, Math.ceil((wrap.scrollTop + vh) / ROW_H) + 8);
    clear(tbody);
    const span = state.fullCols.length + 1;
    if (first > 0) tbody.append(h('tr', { class: 'dsg-ed-pad' }, h('td', { colSpan: span, style: `height:${first * ROW_H}px;padding:0;border:0` })));
    for (let i = first; i < last; i++) tbody.append(renderRow(i));
    if (last < total) tbody.append(h('tr', { class: 'dsg-ed-pad' }, h('td', { colSpan: span, style: `height:${(total - last) * ROW_H}px;padding:0;border:0` })));
    navIn.value = String(Math.min(state.cur.r + 1, Math.max(1, total)));
    navTotal.textContent = `de ${dataCount()}`;
    hint.textContent = state.readOnly ? 'Somente leitura' : pk.length ? `Chave primária: ${pk.join(', ')}` : 'Sem chave primária: atualizações usam todos os valores da linha';
  }
  wrap.addEventListener('scroll', () => { if (!state.editing) render(); });

  function scrollToRow(r) {
    const top = r * ROW_H, bottom = top + ROW_H + ROW_H;
    if (top < wrap.scrollTop) wrap.scrollTop = top;
    else if (bottom > wrap.scrollTop + wrap.clientHeight) wrap.scrollTop = bottom - wrap.clientHeight;
  }

  // ---- seleção e navegação ----
  async function moveTo(r, c, extend = false) {
    r = Math.max(0, Math.min(totalRows() - 1, r)); c = Math.max(0, Math.min(state.fullCols.length - 1, c));
    if (r !== state.cur.r && !(await commitRow(state.cur.r))) return false;
    if (!state.rows[r] && state.rows.length === 0 && !state.readOnly) await ensureNewRow();
    state.cur = { r, c };
    if (!extend) state.sel = new Set([r]); else state.sel.add(r);
    scrollToRow(r);
    render();
    return true;
  }
  const goTo = (r) => moveTo(Number.isFinite(r) ? r : 0, state.cur.c);

  async function ensureNewRow() { /* a linha "*" existe virtualmente; é materializada ao editar */ }

  async function selectRow(i, e) {
    if (e.shiftKey) { const [a, b] = [Math.min(state.cur.r, i), Math.max(state.cur.r, i)]; state.sel = new Set(); for (let k = a; k <= b; k++) state.sel.add(k); render(); return; }
    if (e.ctrlKey || e.metaKey) { state.sel.has(i) ? state.sel.delete(i) : state.sel.add(i); render(); return; }
    await moveTo(i, state.cur.c);
    wrap.focus();
  }

  function cellDown(e, i, j) {
    if (e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA') return;
    e.preventDefault();
    wrap.focus();
    if (state.editing && !(state.editing.r === i && state.editing.c === j)) endEdit(true);
    // render() recria as células a cada mousedown, então "dblclick" nunca chega: o segundo clique é detectado por detail
    if (e.detail >= 2) { moveTo(i, j).then((ok) => { if (ok) beginEdit(i, j); }); return; }
    moveTo(i, j);
  }

  // ---- edição de célula ----
  function materialize(i) {
    if (state.readOnly) return null;
    if (state.rows[i]) return state.rows[i];
    if (i !== state.rows.length) return null;
    const rec = { orig: state.fullCols.map(() => null), row: state.fullCols.map(() => null), kind: 'new', touched: new Set() };
    state.rows.push(rec);
    return rec;
  }

  function beginEdit(i, j, initial = null) {
    const c = state.fullCols[j];
    if (state.readOnly || c.readonly) return;
    if (!materialize(i)) return;
    const rec = state.rows[i];
    if (c.big && initial == null) { bigEditor(i, j); return; }
    if (typeFamily(c.type) === 'bit') { setCell(i, j, rec.row[j] === '1' ? '0' : '1'); return; }
    state.editing = { r: i, c: j, initial };
    state.cur = { r: i, c: j };
    render();
    const inp = tbody.querySelector(`td[data-r="${i}"][data-c="${j}"] input[type=text]`);
    inp?.focus();
    if (inp && initial == null) inp.select();
  }

  function fillEditor(td, c, i, j) {
    const rec = state.rows[i];
    const init = state.editing.initial;
    const val = init != null ? init : (rec.row[j] ?? '');
    const inp = h('input', { type: 'text', value: val, spellcheck: false,
      onkeydown: (e) => {
        if (e.key === 'Enter') { e.preventDefault(); e.stopPropagation(); endEdit(true).then(() => moveTo(state.cur.r + (e.shiftKey ? -1 : 0), state.cur.c)); }
        else if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); endEdit(false); }
        else if (e.key === 'Tab') { e.preventDefault(); e.stopPropagation(); endEdit(true).then(() => moveTo(state.cur.r, state.cur.c + (e.shiftKey ? -1 : 1))); }
        else if (e.ctrlKey && e.key === '0') { e.preventDefault(); e.stopPropagation(); inp.dataset.null = '1'; endEdit(true); }
      },
      onblur: () => { if (state.editing) endEdit(true); } });
    td.append(inp);
    if (init != null) setTimeout(() => { inp.focus(); inp.setSelectionRange(inp.value.length, inp.value.length); });
  }

  async function endEdit(commit) {
    const e = state.editing;
    if (!e) return true;
    const inp = tbody.querySelector(`td[data-r="${e.r}"][data-c="${e.c}"] input[type=text]`);
    state.editing = null;
    if (commit && inp) {
      const c = state.fullCols[e.c];
      if (inp.dataset.null === '1') setCell(e.r, e.c, null, true);
      else {
        const p = ED.parseInput(inp.value, c);
        if (p.error) { await alertBox(p.error, 'cas Management Studio', 'error'); state.editing = e; render(); tbody.querySelector(`td[data-r="${e.r}"][data-c="${e.c}"] input[type=text]`)?.focus(); return false; }
        if (p.value !== state.rows[e.r].row[e.c] || (state.rows[e.r].kind === 'new' && state.rows[e.r].row[e.c] == null && p.value !== '')) setCell(e.r, e.c, p.value, true);
        else if (state.rows[e.r].kind === 'new' && p.value === '' && typeFamily(c.type) === 'string') setCell(e.r, e.c, '', true);
      }
    }
    render();
    wrap.focus({ preventScroll: true });
    return true;
  }

  function setCell(i, j, v, silent = false) {
    const rec = materialize(i);
    if (!rec) return;
    rec.row[j] = v;
    rec.touched.add(j);
    if (rec.kind === 'clean') rec.kind = 'edit';
    if (rec.kind === 'edit' && rec.row.every((x, k) => x === rec.orig[k])) rec.kind = 'clean';
    if (!silent) render();
    doc?.setDirty?.(state.rows.some((r) => r.kind !== 'clean'));
  }

  /** Valores longos/binários: diálogo de edição. */
  function bigEditor(i, j) {
    const c = state.fullCols[j], rec = state.rows[i] || materialize(i);
    if (!rec) return;
    const ta = h('textarea', { class: 'inp', style: 'width:100%;height:240px', value: rec.row[j] ?? '', spellcheck: false });
    const isNull = h('input', { type: 'checkbox', checked: rec.row[j] == null });
    showDialog({
      title: `Editar valor - ${c.name} (${c.type})`, icon: 'edit', width: 560,
      content: h('div', { class: 'form' }, ta, h('label', { class: 'chk' }, isNull, h('span', null, 'Definir como NULL'))),
      buttons: [{ text: 'OK', primary: true, onClick: () => {
        if (isNull.checked) { setCell(i, j, null); return true; }
        const p = ED.parseInput(ta.value, c);
        if (p.error) throw new Error(p.error);
        setCell(i, j, p.value);
        return true;
      } }, { text: 'Cancelar', cancel: true }],
    });
  }

  // ---- confirmar / reverter linha ----
  const colIndexByName = new Map(cols.map((c, i) => [c.name, i]));
  async function runOne(sql) {
    const r = await studio.exec(server, sql, { db });
    return r.results || [];
  }

  /** Grava a linha pendente. false = erro (a linha continua em edição). */
  async function commitRow(i) {
    if (state.committing) return false;
    state.committing = true;
    try { return await commitRowNow(i); } finally { state.committing = false; }
  }

  async function commitRowNow(i) {
    const rec = state.rows[i];
    if (!rec || rec.kind === 'clean') return true;
    if (state.editing && state.editing.r === i) { if (!(await endEdit(true))) return false; }
    const fc = state.fullCols;
    try {
      if (rec.kind === 'new') {
        if (!rec.touched.size && fc.every((c) => c.readonly || c.nullable)) { state.rows.splice(i, 1); render(); doc?.setDirty?.(false); return true; }
        const missing = fc.find((c, j) => !c.readonly && !c.nullable && !rec.touched.has(j) && !c.hasDefault);
        void missing;
        const ins = ED.insertStatement(schema, name, fc, rec.row, rec.touched);
        const re = ED.rereadStatement(schema, name, fc, pk, rec.row);
        const res = await runOne(re ? `${ins}; ${re}` : ins);
        const got = res[res.length - 1];
        if (re && got?.rows?.[0]) rec.row = [...got.rows[0]];
        rec.orig = [...rec.row]; rec.kind = 'clean'; rec.touched = new Set();
        if (i === state.rows.length - 1) { /* a próxima linha "*" aparece sozinha */ }
      } else {
        const upd = ED.updateStatement(schema, name, fc, pk, rec.orig, rec.row);
        if (upd) {
          const res = await runOne(ED.withRowCount(upd));
          const n = Number(res[res.length - 1]?.rows?.[0]?.[0] ?? 0);
          const bad = ED.rowCountProblem(n, pk.length > 0);
          if (bad) { await alertBox(bad, 'cas Management Studio', 'error'); return false; }
          const re = ED.rereadStatement(schema, name, fc, pk.length ? pk : [], rec.row);
          if (re) { const g = (await runOne(re))[0]; if (g?.rows?.[0]) rec.row = [...g.rows[0]]; }
        }
        rec.orig = [...rec.row]; rec.kind = 'clean'; rec.touched = new Set();
      }
    } catch (e) {
      await alertBox(e.message || String(e), 'cas Management Studio', 'error');
      return false;
    }
    doc?.setDirty?.(state.rows.some((r) => r.kind !== 'clean'));
    render();
    return true;
  }

  function revertRow(i) {
    const rec = state.rows[i];
    if (!rec) return;
    if (state.editing) { state.editing = null; }
    if (rec.kind === 'new') state.rows.splice(i, 1);
    else { rec.row = [...rec.orig]; rec.kind = 'clean'; rec.touched = new Set(); }
    doc?.setDirty?.(state.rows.some((r) => r.kind !== 'clean'));
    render();
  }

  async function deleteRows() {
    if (state.readOnly) return;
    const rows = state.rows;
    const idx = [...state.sel].filter((i) => state.rows[i]).sort((a, b) => b - a);
    if (!idx.length) return;
    const a = await confirmBox(`Você está prestes a excluir permanentemente ${idx.length} linha(s). Se você clicar em Sim, não poderá desfazer esse comando.\n\nDeseja continuar?`, 'cas Management Studio', ['Sim', 'Não']);
    if (a !== 'Sim') return;
    for (const i of idx) {
      if (state.rows !== rows) return;
      const rec = rows[i];
      try {
        if (rec.kind !== 'new') {
          const res = await runOne(ED.withRowCount(ED.deleteStatement(schema, name, state.fullCols, pk, rec.orig)));
          const n = Number(res[res.length - 1]?.rows?.[0]?.[0] ?? 0);
          const bad = ED.rowCountProblem(n, pk.length > 0, 'excluir');
          if (bad) { await alertBox(bad, 'cas Management Studio', 'error'); return; }
        }
        rows.splice(i, 1);
      } catch (e) { await alertBox(e.message || String(e), 'cas Management Studio', 'error'); return; }
    }
    state.cur.r = Math.max(0, Math.min(state.cur.r, totalRows() - 1));
    state.sel = new Set([state.cur.r]);
    doc?.setDirty?.(state.rows.some((r) => r.kind !== 'clean'));
    render();
  }

  // ---- carregar ----
  async function reload() {
    if (state.rows.some((r) => r.kind !== 'clean')) {
      const a = await confirmBox('Há alterações não gravadas. Descartá-las e executar a consulta novamente?', 'cas Management Studio', ['Sim', 'Não']);
      if (a !== 'Sim') return;
    }
    const sql = sqlBox.value.trim() || state.sql;
    state.sql = sql;
    sqlMsg.hidden = true;
    state.editing = null;
    studio.status('Executando consulta...', 'busy');
    try {
      const r = await studio.exec(server, sql, { db, maxRows: 100000 });
      const res = r.results?.[0];
      if (!res) throw new Error('A consulta não devolveu um conjunto de resultados.');
      const map = res.columns.map((c) => colIndexByName.get(c.name) ?? -1);
      const sameShape = map.length === cols.length && map.every((m) => m >= 0) && new Set(map).size === map.length;
      const used = sameShape ? map.map((m) => ({ ...cols[m] })) : res.columns.map((c) => ({ name: c.name, type: c.type, nullable: true, readonly: true, big: false, lob: false }));
      const sourceProven = hasOriginalSource(sql, originalSql, r.results.length);
      state.readOnly = !sourceProven || !sameShape || !pkOrAllCovered(used);
      state.fullCols = used;
      if (!sourceProven) showMsg('A origem da consulta não foi comprovada: exibindo somente leitura.');
      else if (!sameShape) showMsg('O resultado não corresponde às colunas da tabela: exibindo somente leitura.');
      else if (!pkOrAllCovered(used)) showMsg('O resultado não inclui todas as colunas da chave primária: exibindo somente leitura.');
      state.rows = res.rows.map((row) => ({ orig: [...row], row: [...row], kind: 'clean', touched: new Set() }));
      if (res.truncated) showMsg('O resultado foi truncado no limite de linhas.');
      state.cur = { r: 0, c: 0 }; state.sel = new Set([0]);
      layoutCols(); wrap.scrollTop = 0; render();
      doc?.setDirty?.(false);
      studio.status(`${state.rows.length} linha(s)`, 'ok');
    } catch (e) {
      studio.status('Erro na consulta', 'error');
      showMsg(e.message || String(e), true);
    }
  }
  const pkOrAllCovered = (used) => !pk.length || pk.every((n) => used.some((c) => c.name === n));
  function showMsg(t, err = false) { sqlMsg.hidden = false; sqlMsg.className = 'dsg-qd-msg' + (err ? ' err' : ''); sqlMsg.textContent = t; }

  // ---- teclado ----
  wrap.addEventListener('keydown', async (e) => {
    if (state.editing) return;
    const { r, c } = state.cur;
    const k = e.key;
    if (k === 'ArrowDown') { e.preventDefault(); moveTo(r + 1, c, e.shiftKey); }
    else if (k === 'ArrowUp') { e.preventDefault(); moveTo(r - 1, c, e.shiftKey); }
    else if (k === 'ArrowLeft') { e.preventDefault(); moveTo(r, c - 1); }
    else if (k === 'ArrowRight') { e.preventDefault(); moveTo(r, c + 1); }
    else if (k === 'Tab') { e.preventDefault(); moveTo(r, c + (e.shiftKey ? -1 : 1)); }
    else if (k === 'PageDown') { e.preventDefault(); moveTo(r + Math.floor(wrap.clientHeight / ROW_H), c); }
    else if (k === 'PageUp') { e.preventDefault(); moveTo(r - Math.floor(wrap.clientHeight / ROW_H), c); }
    else if (k === 'Home' && e.ctrlKey) { e.preventDefault(); moveTo(0, 0); }
    else if (k === 'End' && e.ctrlKey) { e.preventDefault(); moveTo(totalRows() - 1, c); }
    else if (k === 'Home') { e.preventDefault(); moveTo(r, 0); }
    else if (k === 'End') { e.preventDefault(); moveTo(r, state.fullCols.length - 1); }
    else if (k === 'Enter') { e.preventDefault(); if (state.rows[r]?.kind !== 'clean' && state.rows[r]) { if (await commitRow(r)) moveTo(r + 1, c); } else moveTo(r + 1, c); }
    else if (k === 'F2') { e.preventDefault(); beginEdit(r, c); }
    else if (k === 'Escape') { e.preventDefault(); revertRow(r); }
    else if (k === 'Delete') { e.preventDefault(); deleteRows(); }
    else if (e.ctrlKey && k === '0') { e.preventDefault(); const col = state.fullCols[c]; if (!col.readonly && (col.nullable || state.rows[r]?.kind === 'new')) { if (!col.nullable) { toast(`A coluna ${col.name} não permite nulos.`, 'warning'); return; } materialize(r); setCell(r, c, null); } }
    else if ((e.ctrlKey || e.metaKey) && k.toLowerCase() === 'c') { const v = state.rows[r]?.row[c]; navigator.clipboard?.writeText(v == null ? '' : String(v)); }
    else if ((e.ctrlKey || e.metaKey) && k.toLowerCase() === 'v') { e.preventDefault(); const t = await navigator.clipboard?.readText?.().catch(() => null); if (t != null) { const col = state.fullCols[c]; const p = ED.parseInput(t, col); if (p.error) alertBox(p.error, 'cas Management Studio', 'error'); else if (materialize(r) && !col.readonly) setCell(r, c, p.value); } }
    else if (k.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) { e.preventDefault(); beginEdit(r, c, k); }
  });
  wrap.addEventListener('contextmenu', (e) => {
    const td = e.target.closest('td');
    if (!td) return;
    const i = Number(td.dataset.r ?? td.parentElement?.dataset.r);
    if (!Number.isFinite(i) || !state.rows[i]) return;
    if (!state.sel.has(i)) { state.sel = new Set([i]); state.cur.r = i; render(); }
    contextMenu(e, [
      { text: 'Excluir', icon: 'delete', shortcut: 'Del', disabled: state.readOnly, onClick: deleteRows },
      { text: 'Definir como NULL', shortcut: 'Ctrl+0', disabled: state.readOnly, onClick: () => { const col = state.fullCols[state.cur.c]; if (col.readonly || !col.nullable) return; setCell(i, state.cur.c, null); } },
      '-',
      { text: 'Copiar', icon: 'copy', shortcut: 'Ctrl+C', onClick: () => navigator.clipboard?.writeText(String(state.rows[i].row[state.cur.c] ?? '')) },
      { text: 'Reverter linha', shortcut: 'Esc', disabled: state.rows[i].kind === 'clean', onClick: () => revertRow(i) },
    ]);
  });

  // ---- barra "Designer de Consultas" ----
  const panes = { diagram: false, criteria: false, sql: false, results: true };
  let builder = null, builderHost = h('div', { class: 'dsg-ed-panes', hidden: true });
  async function syncPanes() {
    sqlBox.hidden = !panes.sql;
    wrap.hidden = !panes.results;
    nav.hidden = !panes.results;
    const wantBuilder = panes.diagram || panes.criteria;
    builderHost.hidden = !wantBuilder;
    if (wantBuilder && !builder) {
      const { mountQueryBuilder } = await import('./designer-query.js');
      builder = await mountQueryBuilder(builderHost, { server, db, sql: sqlBox.value, results: false, onSql: (s) => { sqlBox.value = s; } });
    }
    builder?.showPanes({ diagram: panes.diagram, criteria: panes.criteria, sql: false });
    if (panes.results) render();
  }
  const toggle = (key) => () => { panes[key] = !panes[key]; tb.buttons[key]?.classList.toggle('active', panes[key]); syncPanes(); };
  const tb = toolbar([
    { icon: 'refresh', text: 'Executar SQL', title: 'Executar SQL (Ctrl+R)', onClick: () => reload() },
    { icon: 'parse', title: 'Verificar SQL', onClick: async () => { try { const { parse } = await import('./api.js').then((m) => ({ parse: m.api.parse })); const r = await parse(sqlBox.value); showMsg(r.valid ? 'A sintaxe está correta.' : r.errors.map((x) => `Linha ${x.line}: ${x.message}`).join('\n'), !r.valid); } catch (e) { showMsg(e.message, true); } } },
    '-',
    { id: 'diagram', icon: 'diagram', text: 'Diagrama', title: 'Mostrar/ocultar o painel Diagrama', onClick: toggle('diagram') },
    { id: 'criteria', icon: 'grid', text: 'Critérios', title: 'Mostrar/ocultar o painel Critérios', onClick: toggle('criteria') },
    { id: 'sql', icon: 'sqlFile', text: 'SQL', title: 'Mostrar/ocultar o painel SQL (editável)', onClick: toggle('sql') },
    { id: 'results', icon: 'table', text: 'Resultados', title: 'Mostrar/ocultar o painel Resultados', active: true, onClick: toggle('results') },
    '-',
    { icon: 'delete', title: 'Excluir linha(s) selecionada(s)', onClick: deleteRows },
  ], 'dsg-ed-tb');

  const root = h('div', { class: 'dsg-doc dsg-ed' }, tb, h('div', { class: 'dsg-ed-main' }, builderHost, sqlBox, sqlMsg, wrap, nav));
  root.addEventListener('keydown', (e) => { if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'r' && e.target !== sqlBox) { e.preventDefault(); reload(); } });

  doc = await studio.openDocument({
    id: `edit-data:${server.id || server.name}:${db}:${schema}.${name}:${Date.now()}`, title, icon: 'table',
    render: (container, d) => { doc = d; container.append(root); layoutCols(); sqlBox.value = state.sql; reload(); },
    onClose: async () => {
      if (!state.rows.some((r) => r.kind !== 'clean')) return true;
      const a = await confirmBox('Há alterações não gravadas nesta grade. Fechar mesmo assim?', 'cas Management Studio', ['Sim', 'Não']);
      return a === 'Sim';
    },
  });
  return doc;
}

export { icon };
