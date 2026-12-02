// Modelo do Designer de Consultas: SELECT (subconjunto) ↔ modelo gráfico. Puro, sem DOM.
// Modelo: {distinct, top, tables:[{id, schema, name, alias, args, x, y, cols}], joins:[{table, type, conds:[{l:{t,col}, op, r:{t,col}}]}],
//   columns:[{t, name, expr, alias, agg, output, sort, sortOrder, filter, or:[], grp}], rawWhere:[], rawGroup:[], rawOrder:[], having:'', groupBy}
// parseQuery(sql) → {model} | {error}. buildSql(model) → string. Texto que não cabe no modelo vira {error} (o SQL é mantido).
import { sqlTokens, unquoteId, qn } from './sql.js';

const RESERVED = new Set('ADD ALL ALTER AND ANY AS ASC AUTHORIZATION BACKUP BEGIN BETWEEN BREAK BROWSE BULK BY CASCADE CASE CHECK CHECKPOINT CLOSE CLUSTERED COALESCE COLLATE COLUMN COMMIT COMPUTE CONSTRAINT CONTAINS CONTINUE CONVERT CREATE CROSS CURRENT CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP CURRENT_USER CURSOR DATABASE DBCC DEALLOCATE DECLARE DEFAULT DELETE DENY DESC DISK DISTINCT DISTRIBUTED DOUBLE DROP DUMP ELSE END ERRLVL ESCAPE EXCEPT EXEC EXECUTE EXISTS EXIT EXTERNAL FETCH FILE FILLFACTOR FOR FOREIGN FREETEXT FROM FULL FUNCTION GOTO GRANT GROUP HAVING HOLDLOCK IDENTITY IDENTITY_INSERT IDENTITYCOL IF IN INDEX INNER INSERT INTERSECT INTO IS JOIN KEY KILL LEFT LIKE LINENO LOAD MERGE NATIONAL NOCHECK NONCLUSTERED NOT NULL NULLIF OF OFF OFFSETS ON OPEN OPENDATASOURCE OPENQUERY OPENROWSET OPENXML OPTION OR ORDER OUTER OVER PERCENT PIVOT PLAN PRECISION PRIMARY PRINT PROC PROCEDURE PUBLIC RAISERROR READ READTEXT RECONFIGURE REFERENCES REPLICATION RESTORE RESTRICT RETURN REVERT REVOKE RIGHT ROLLBACK ROWCOUNT ROWGUIDCOL RULE SAVE SCHEMA SECURITYAUDIT SELECT SEMANTICKEYPHRASETABLE SEMANTICSIMILARITYDETAILSTABLE SEMANTICSIMILARITYTABLE SESSION_USER SET SETUSER SHUTDOWN SOME STATISTICS SYSTEM_USER TABLE TABLESAMPLE TEXTSIZE THEN TO TOP TRAN TRANSACTION TRIGGER TRUNCATE TRY_CONVERT TSEQUAL UNION UNIQUE UNPIVOT UPDATE UPDATETEXT USE USER VALUES VARYING VIEW WAITFOR WHEN WHERE WHILE WITH WITHIN WRITETEXT'.split(' '));
/** Identificador sem colchetes quando é seguro (estilo do SSMS no painel SQL). */
export const qi = (s) => (/^[A-Za-z_][A-Za-z0-9_]*$/.test(s) && !RESERVED.has(String(s).toUpperCase()) ? s : qn(s));

export const AGGREGATES = [['', 'Agrupar por'], ['SUM', 'Soma'], ['AVG', 'Média'], ['MIN', 'Mínimo'], ['MAX', 'Máximo'], ['COUNT', 'Contagem'], ['COUNT_BIG', 'Contagem (bigint)'], ['STDEV', 'Desvio padrão'], ['VAR', 'Variância']];
export const JOIN_TYPES = ['INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS'];
const NOT_COLUMN = new Set(['NULL', 'CURRENT_TIMESTAMP', 'CURRENT_USER', 'SESSION_USER', 'SYSTEM_USER', 'USER', 'DEFAULT', 'CURRENT_DATE', 'CURRENT_TIME']);

let tid = 0;
export const newQuery = () => ({ distinct: false, top: null, tables: [], joins: [], columns: [], rawWhere: [], rawGroup: [], rawOrder: [], having: '', groupBy: false });
export const newTable = (schema, name, extra = {}) => ({ id: 't' + (++tid), schema: schema ?? null, name, alias: null, args: null, x: 20, y: 20, cols: [], ...extra });
export const newColumn = (t, name, extra = {}) => ({ t, name, expr: null, alias: '', agg: '', output: true, sort: '', sortOrder: 0, filter: '', or: [], grp: false, ...extra });

export const tableOf = (m, id) => m.tables.find((t) => t.id === id) || null;
/** Qualificador usado nas referências: alias ou esquema.nome. */
export const tq = (t) => (t.alias ? qi(t.alias) : (t.schema ? qi(t.schema) + '.' : '') + qi(t.name));
export const refText = (m, c) => {
  if (c.expr != null) return c.expr;
  const t0 = c.t ? tableOf(m, c.t) : null;
  const t = t0 && (m.tables.length > 1 || t0.alias) ? t0 : null;
  if (c.name === '*') return t ? `${tq(t)}.*` : '*';
  return t ? `${tq(t)}.${qi(c.name)}` : qi(c.name);
};
const itemText = (m, c) => {
  const r = refText(m, c);
  return (c.agg ? `${c.agg}(${r})` : r) + (c.alias ? ` AS ${qi(c.alias)}` : '');
};
const OPS = /^(?:=|<>|!=|<=|>=|<|>|!<|!>|(?:LIKE|NOT|IN|BETWEEN|IS)\b)/i;
export const filterCond = (ref, f) => { const s = String(f).trim(); return OPS.test(s) ? `${ref} ${s}` : `${ref} = ${s}`; };

function tableSource(t) {
  return (t.schema ? qi(t.schema) + '.' : '') + qi(t.name) + (t.args != null ? `(${t.args})` : '') + (t.alias ? ` AS ${qi(t.alias)}` : '');
}

export function buildSql(m) {
  if (!m.tables.length) return '';
  const outs = m.columns.filter((c) => c.output);
  const sel = outs.length ? outs.map((c) => itemText(m, c)).join(', ') : '*';
  const lines = [`SELECT        ${m.distinct ? 'DISTINCT ' : ''}${m.top != null ? `TOP (${m.top}) ` : ''}${sel}`];
  // FROM
  const from = [];
  m.tables.forEach((t, i) => {
    const j = m.joins.find((x) => x.table === t.id);
    if (i === 0) from.push(tableSource(t));
    else if (j) {
      const on = j.type === 'CROSS' ? '' : ' ON ' + j.conds.map((c) => `${refText(m, { t: c.l.t, name: c.l.col })} ${c.op} ${refText(m, { t: c.r.t, name: c.r.col })}`).join(' AND ');
      from.push(`${j.type === 'INNER' ? 'INNER' : j.type === 'CROSS' ? 'CROSS' : j.type + ' OUTER'} JOIN ${tableSource(t)}${on}`);
    } else from.push(`, ${tableSource(t)}`);
  });
  let fromText = '';
  from.forEach((p, i) => { fromText += i === 0 ? p : p.startsWith(',') ? `,\n                         ${p.slice(2)}` : ` ${p.split(' JOIN ')[0]} JOIN`; });
  // junta cada JOIN na linha seguinte, como o SSMS
  const fl = [];
  from.forEach((p, i) => {
    if (i === 0) fl.push(p);
    else if (p.startsWith(',')) { fl[fl.length - 1] += ','; fl.push(p.slice(2)); }
    else { const k = p.indexOf(' JOIN '); fl[fl.length - 1] += ' ' + p.slice(0, k) + ' JOIN'; fl.push(p.slice(k + 6)); }
  });
  lines.push('FROM            ' + fl.map((x, i) => (i ? '                         ' + x : x)).join('\n'));
  // WHERE / HAVING
  const where = [], having = [];
  for (const c of m.columns) {
    const parts = [c.filter, ...(c.or || [])].filter((x) => String(x || '').trim());
    if (!parts.length) continue;
    const ref = c.agg ? `${c.agg}(${refText(m, c)})` : refText(m, c);
    const conds = parts.map((f) => filterCond(ref, f));
    (c.agg ? having : where).push(`(${conds.join(' OR ')})`);
  }
  const raw = m.rawWhere || [];
  if (raw.length) where.push(...raw.map((r) => (where.length || raw.length > 1 ? `(${r})` : r)));
  if (where.length) lines.push('WHERE        ' + where.join(' AND '));
  // GROUP BY
  const grouped = m.groupBy || m.columns.some((c) => c.agg);
  if (grouped) {
    const g = m.columns.filter((c) => !c.agg && c.name !== '*' && (c.output || c.sortOrder || c.sort || c.grp)).map((c) => refText(m, c));
    const all = [...new Set([...g, ...(m.rawGroup || [])])];
    if (all.length) lines.push('GROUP BY ' + all.join(', '));
  }
  const hv = [...having, ...(m.having ? [m.having] : [])];
  if (hv.length) lines.push('HAVING ' + hv.join(' AND '));
  // ORDER BY
  const ord = m.columns.filter((c) => c.sort).sort((a, b) => (a.sortOrder || 99) - (b.sortOrder || 99))
    .map((c) => (c.agg ? `${c.agg}(${refText(m, c)})` : refText(m, c)) + (c.sort === 'DESC' ? ' DESC' : ''));
  const allOrd = [...ord, ...(m.rawOrder || [])];
  if (allOrd.length) lines.push('ORDER BY ' + allOrd.join(', '));
  return lines.join('\n');
}

// ---------------------------------------------------------------------------------------------
// Análise
// ---------------------------------------------------------------------------------------------
const fail = (error) => ({ error });
const BAD_KW = ['UNION', 'INTERSECT', 'EXCEPT', 'INTO', 'FOR', 'OPTION', 'OFFSET', 'FETCH'];

export function parseQuery(sql) {
  const src = String(sql ?? '');
  const raw = sqlTokens(src).filter((t) => t.t !== 'ws' && t.t !== 'comment');
  if (!raw.length) return { model: newQuery() };
  let d = 0;
  const T = raw.map((t) => { if (t.v === ')') d--; const x = { ...t, d, u: t.t === 'word' ? t.v.toUpperCase() : t.v }; if (t.v === '(') d++; return x; });
  if (d !== 0) return fail('Parênteses não balanceados.');
  while (T.length && T[T.length - 1].v === ';') T.pop();
  if (T.some((t) => t.v === ';')) return fail('O Designer de Consultas aceita apenas uma instrução SELECT.');
  if (T[0].u !== 'SELECT') return fail(T[0].u === 'WITH' ? 'Expressões de tabela comuns (WITH) não são suportadas pelo designer gráfico.' : 'O designer gráfico só entende instruções SELECT.');
  const bad = T.find((t) => t.d === 0 && t.t === 'word' && BAD_KW.includes(t.u));
  if (bad) return fail(`A cláusula ${bad.u} não é suportada pelo designer gráfico.`);
  const text = (toks) => (toks.length ? src.slice(toks[0].i, toks[toks.length - 1].i + toks[toks.length - 1].v.length) : '');
  const at0 = (u) => T.findIndex((t, i) => i > 0 && t.d === 0 && t.u === u);
  const iFrom = at0('FROM');
  if (iFrom < 0) return fail('A instrução não tem cláusula FROM.');
  const idx = (u, from = 0) => T.findIndex((t, i) => i >= from && t.d === 0 && t.u === u);
  const iWhere = idx('WHERE', iFrom);
  const iGroup = T.findIndex((t, i) => i > iFrom && t.d === 0 && t.u === 'GROUP' && T[i + 1]?.u === 'BY');
  const iHaving = idx('HAVING', iFrom);
  const iOrder = T.findIndex((t, i) => i > iFrom && t.d === 0 && t.u === 'ORDER' && T[i + 1]?.u === 'BY');
  const marks = [[iWhere, 1], [iGroup, 2], [iHaving, 1], [iOrder, 2]].filter(([i]) => i >= 0).sort((a, b) => a[0] - b[0]);
  const end = (start) => { const n = marks.find(([i]) => i > start); return n ? n[0] : T.length; };
  const clause = (i, skip) => (i >= 0 ? T.slice(i + skip, end(i)) : []);
  const m = newQuery();

  // SELECT [DISTINCT] [TOP n]
  let selToks = T.slice(1, iFrom);
  if (selToks[0]?.u === 'DISTINCT') { m.distinct = true; selToks = selToks.slice(1); }
  else if (selToks[0]?.u === 'ALL') selToks = selToks.slice(1);
  if (selToks[0]?.u === 'TOP') {
    const r = selToks[1];
    if (r?.v === '(' && selToks[2]?.t === 'num' && selToks[3]?.v === ')') { m.top = Number(selToks[2].v); selToks = selToks.slice(4); }
    else if (r?.t === 'num') { m.top = Number(r.v); selToks = selToks.slice(2); }
    else return fail('TOP com expressão não é suportado pelo designer gráfico.');
    if (['PERCENT', 'WITH'].includes(selToks[0]?.u)) return fail('TOP ... PERCENT / WITH TIES não é suportado pelo designer gráfico.');
  }

  // FROM
  const fromToks = T.slice(iFrom + 1, end(iFrom));
  const f = parseFrom(fromToks, text, m);
  if (f.error) return f;

  // SELECT list
  if (!selToks.length) return fail('A lista de colunas está vazia.');
  for (const item of splitComma(selToks)) {
    if (!item.length) return fail('Item vazio na lista de colunas.');
    m.columns.push(parseItem(item, m, text));
  }
  // WHERE
  const whereToks = clause(iWhere, 1);
  if (iWhere >= 0 && !whereToks.length) return fail('Cláusula WHERE vazia.');
  if (whereToks.some((t) => t.d === 0 && t.u === 'OR')) m.rawWhere = [text(whereToks)];
  else for (const conj of splitAnd(whereToks)) addConjunct(m, conj, text);

  // GROUP BY / HAVING / ORDER BY
  const groupToks = clause(iGroup, 2);
  if (iGroup >= 0) {
    m.groupBy = true;
    for (const g of splitComma(groupToks)) {
      const r = colRef(g, m);
      if (!r) { m.rawGroup.push(text(g)); continue; }
      const c = m.columns.find((x) => !x.agg && x.expr == null && x.t === r.t && x.name === r.name);
      if (c) c.grp = true; else m.columns.push(newColumn(r.t, r.name, { output: false, grp: true }));
    }
  }
  const hv = clause(iHaving, 1);
  if (hv.length) m.having = text(hv);
  const ordToks = clause(iOrder, 2);
  let n = 0;
  for (const o of splitComma(ordToks)) {
    let toks = o, dir = 'ASC';
    const last = toks[toks.length - 1];
    if (last && (last.u === 'ASC' || last.u === 'DESC') && toks.length > 1) { dir = last.u; toks = toks.slice(0, -1); }
    const r = colRef(toks, m);
    const agg = !r ? aggRef(toks, m) : null;
    const hit = r ? m.columns.find((x) => !x.agg && x.expr == null && x.t === r.t && x.name === r.name && !x.sort) : agg ? m.columns.find((x) => x.agg === agg.agg && x.t === agg.t && x.name === agg.name && !x.sort) : null;
    if (hit) { hit.sort = dir; hit.sortOrder = ++n; }
    else if (r) { m.columns.push(newColumn(r.t, r.name, { output: false, sort: dir, sortOrder: ++n })); }
    else m.rawOrder.push(text(o));
  }
  return { model: m };
}

function splitComma(toks) {
  const out = [[]];
  for (const t of toks) { if (t.d === toks[0]?.d && t.v === ',' ) out.push([]); else out[out.length - 1].push(t); }
  return out[0].length || out.length > 1 ? out : [];
}

/** Divide por AND no nível 0 (relativo ao primeiro token), respeitando BETWEEN ... AND. */
function splitAnd(toks) {
  if (!toks.length) return [];
  const base = Math.min(...toks.map((t) => t.d));
  const out = [[]];
  let between = false;
  for (const t of toks) {
    if (t.d === base && t.u === 'BETWEEN') between = true;
    if (t.d === base && t.u === 'AND') { if (between) between = false; else { out.push([]); continue; } }
    out[out.length - 1].push(t);
  }
  return out.filter((x) => x.length);
}

const isName = (t) => t && (t.t === 'word' || t.t === 'id');
/** [a, b, c] de "a.b.c" (1 a 3 partes) ou null. */
function dotted(toks) {
  if (!toks.length || toks.length % 2 === 0) return null;
  const parts = [];
  for (let i = 0; i < toks.length; i++) {
    if (i % 2 === 0) { if (!isName(toks[i])) return null; parts.push(unquoteId(toks[i])); }
    else if (toks[i].v !== '.') return null;
  }
  return parts.length <= 3 ? parts : null;
}

function resolve(m, parts, lone = true) {
  if (parts.length === 1) {
    if (NOT_COLUMN.has(parts[0].toUpperCase())) return null;
    return lone && m.tables.length === 1 ? { t: m.tables[0].id, name: parts[0] } : null;
  }
  const lc = (s) => String(s).toLowerCase();
  const col = parts[parts.length - 1], q = parts.slice(0, -1);
  const t = m.tables.find((x) => (q.length === 1 ? (x.alias ? lc(x.alias) === lc(q[0]) : lc(x.name) === lc(q[0])) : !x.alias && lc(x.name) === lc(q[1]) && lc(x.schema || 'dbo') === lc(q[0])));
  return t ? { t: t.id, name: col } : null;
}
function colRef(toks, m) {
  if (toks.length >= 3 && toks[toks.length - 1].v === '*' && toks[toks.length - 2].v === '.') {
    const p = dotted(toks.slice(0, -2).concat([{ t: 'word', v: 'x' }]));
    if (!p) return null;
    const r = resolve(m, [...p.slice(0, -1), '*']);
    return r;
  }
  const p = dotted(toks);
  return p ? resolve(m, p) : null;
}
function aggRef(toks, m) {
  if (toks.length < 4 || toks[0].t !== 'word' || toks[1].v !== '(' || toks[toks.length - 1].v !== ')') return null;
  const agg = toks[0].u;
  if (!AGGREGATES.some(([k]) => k === agg)) return null;
  const inner = toks.slice(2, -1);
  if (inner.length === 1 && inner[0].v === '*' && agg.startsWith('COUNT')) return { agg, t: null, name: '*' };
  const r = colRef(inner, m);
  return r ? { agg, ...r } : null;
}

function parseItem(toks, m, text) {
  const n = toks.length;
  const tryBody = (b) => {
    if (!b.length) return null;
    if (b.length === 1 && b[0].v === '*') return newColumn(null, '*');
    const r = colRef(b, m);
    if (r) return newColumn(r.t, r.name);
    const a = aggRef(b, m);
    if (a) return newColumn(a.t, a.name, { agg: a.agg });
    return null;
  };
  const last = toks[n - 1];
  if (n >= 3 && toks[n - 2].u === 'AS' && toks[n - 2].d === toks[0].d && (isName(last) || last.t === 'str')) {
    const al = last.t === 'str' ? last.v.replace(/^N?'|'$/gi, '') : unquoteId(last);
    const c = tryBody(toks.slice(0, n - 2));
    if (c) { c.alias = al; return c; }
    return newColumn(null, '', { expr: text(toks.slice(0, n - 2)), alias: al });
  }
  const whole = tryBody(toks);
  if (whole) return whole;
  if (n >= 2 && isName(last) && last.d === toks[0].d && last.t !== 'word' || (n >= 2 && last.t === 'word' && !['END', 'NULL', 'NOT'].includes(last.u) && toks[n - 2].v !== '.' && toks[n - 2].t !== 'op' && toks[n - 2].u !== 'AS')) {
    const c = tryBody(toks.slice(0, n - 1));
    if (c) { c.alias = unquoteId(last); return c; }
  }
  return newColumn(null, '', { expr: text(toks) });
}

function addConjunct(m, toks, text) {
  let t = toks;
  // remove parênteses externos que envolvem tudo
  while (t.length > 2 && t[0].v === '(' && t[t.length - 1].v === ')' && t.slice(1, -1).every((x) => x.d > t[0].d || false) && !t.slice(1, -1).some((x) => x.d === t[0].d)) t = t.slice(1, -1);
  const whole = text(toks);
  // colref + restante
  let k = 1;
  while (k <= 5 && !(dotted(t.slice(0, k)) && t[k] && t[k].v !== '.' && (t[k].t === 'op' || OPS.test(t[k].v)))) k++;
  const parts = dotted(t.slice(0, k));
  const r = parts ? resolve(m, parts) : null;
  if (!r || k >= t.length) { m.rawWhere.push(whole); return; }
  const rest = text(t.slice(k));
  if (!OPS.test(rest) || /\bOR\b/i.test(t.slice(k).filter((x) => x.d === t[0].d).map((x) => x.u).join(' '))) { m.rawWhere.push(whole); return; }
  let c = m.columns.find((x) => !x.agg && x.expr == null && x.t === r.t && x.name === r.name && !x.filter);
  if (!c) { c = newColumn(r.t, r.name, { output: false }); m.columns.push(c); }
  c.filter = rest;
}

function parseFrom(toks, text, m) {
  let i = 0;
  const peek = (k = 0) => toks[i + k];
  const readSource = () => {
    if (peek()?.v === '(') return fail('Subconsultas na cláusula FROM não são suportadas pelo designer gráfico.');
    const nameToks = [];
    while (isName(peek()) && (nameToks.length % 2 === 0)) {
      nameToks.push(toks[i++]);
      if (peek()?.v === '.' && peek().d === nameToks[0].d) nameToks.push(toks[i++]); else break;
    }
    if (nameToks.length % 2 === 0) return fail('Nome de tabela inválido na cláusula FROM.');
    const parts = dotted(nameToks);
    if (!parts) return fail('Nome de tabela inválido na cláusula FROM (nomes com 4 partes não são suportados).');
    let args = null;
    if (peek()?.v === '(') {
      const open = peek(); let k = 1;
      while (toks[i + k] && !(toks[i + k].v === ')' && toks[i + k].d === open.d)) k++;
      args = text(toks.slice(i + 1, i + k));
      i += k + 1;
    }
    let alias = null;
    if (peek()?.u === 'AS') { i++; if (!isName(peek())) return fail('Alias inválido.'); alias = unquoteId(toks[i++]); }
    else if (isName(peek()) && !['INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS', 'JOIN', 'ON', 'OUTER', 'WITH'].includes(peek().u)) alias = unquoteId(toks[i++]);
    if (peek()?.u === 'WITH') return fail('Dicas de tabela (WITH) não são suportadas pelo designer gráfico.');
    const name = parts[parts.length - 1], schema = parts.length > 1 ? parts[parts.length - 2] : null;
    if (parts.length === 3) return fail('Nomes de três partes (banco.esquema.objeto) não são suportados pelo designer gráfico.');
    const t = newTable(schema, name, { alias, args });
    t.x = 20 + m.tables.length * 190; t.y = 20;
    m.tables.push(t);
    return { t };
  };
  const first = readSource();
  if (first.error) return first;
  while (i < toks.length) {
    const t = peek();
    if (t.v === ',') { i++; const s = readSource(); if (s.error) return s; continue; }
    let type = null;
    if (t.u === 'JOIN') type = 'INNER';
    else if (['INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS'].includes(t.u)) { type = t.u; i++; if (peek()?.u === 'OUTER') i++; }
    else if (t.u === 'OUTER') return fail('Sintaxe de junção não suportada.');
    else return fail(`Sintaxe não suportada na cláusula FROM perto de "${t.v}".`);
    if (peek()?.u !== 'JOIN') return fail('Esperado JOIN na cláusula FROM.');
    i++;
    const s = readSource();
    if (s.error) return s;
    const join = { table: s.t.id, type, conds: [] };
    if (type !== 'CROSS') {
      if (peek()?.u !== 'ON') return fail('Esperado ON após JOIN.');
      i++;
      const start = i;
      while (i < toks.length && !(toks[i].d === 0 && (toks[i].v === ',' || ['JOIN', 'INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS'].includes(toks[i].u)))) i++;
      const onToks = toks.slice(start, i);
      for (const conj of splitAnd(onToks)) {
        let c = conj;
        while (c.length > 2 && c[0].v === '(' && c[c.length - 1].v === ')' && !c.slice(1, -1).some((x) => x.d === c[0].d)) c = c.slice(1, -1);
        const opAt = c.findIndex((x, k) => k > 0 && x.t === 'op' && ['=', '<>', '!=', '<', '>', '<=', '>='].includes(x.v));
        if (opAt < 0) return fail('Condição de junção não suportada pelo designer gráfico (use "coluna = coluna").');
        const lp = dotted(c.slice(0, opAt)), rp = dotted(c.slice(opAt + 1));
        const l = lp && lp.length > 1 ? resolve(m, lp) : null, r = rp && rp.length > 1 ? resolve(m, rp) : null;
        if (!l || !r) return fail('Condição de junção não suportada pelo designer gráfico (use "tabela.coluna = tabela.coluna").');
        join.conds.push({ l: { t: l.t, col: l.name }, op: c[opAt].v, r: { t: r.t, col: r.name } });
      }
      if (!join.conds.length) return fail('JOIN sem condição.');
    }
    m.joins.push(join);
  }
  return {};
}

// ---------------------------------------------------------------------------------------------
// Operações do modelo (usadas pela UI; puras)
// ---------------------------------------------------------------------------------------------
export function hasColumn(m, t, name) { return m.columns.find((c) => c.t === t && c.name === name && c.expr == null && !c.agg && c.name !== '*') || null; }

/** Marca/desmarca a saída de uma coluna do diagrama. */
export function toggleOutput(m, t, name, on) {
  m.columns = m.columns.filter((c) => !(c.name === '*' && c.expr == null && !c.agg));
  let c = hasColumn(m, t, name);
  if (on) { if (c) c.output = true; else m.columns.push(newColumn(t, name)); }
  else if (c) { if (c.filter || c.sort || (c.or || []).length) c.output = false; else m.columns = m.columns.filter((x) => x !== c); }
}

/** Remove uma tabela e tudo que a referencia. */
export function removeTable(m, id) {
  m.tables = m.tables.filter((t) => t.id !== id);
  m.joins = m.joins.filter((j) => j.table !== id);
  for (const j of m.joins) j.conds = j.conds.filter((c) => c.l.t !== id && c.r.t !== id);
  m.joins = m.joins.filter((j) => j.type === 'CROSS' || j.conds.length);
  m.columns = m.columns.filter((c) => c.t !== id);
}

/** Cria uma relação entre duas colunas (a mais tardia na ordem recebe o JOIN). */
export function addRelation(m, a, b, type = 'INNER') {
  if (a.t === b.t) return null;
  const ia = m.tables.findIndex((t) => t.id === a.t), ib = m.tables.findIndex((t) => t.id === b.t);
  if (ia < 0 || ib < 0) return null;
  let [early, late] = ia < ib ? [a, b] : [b, a];
  let j = m.joins.find((x) => x.table === late.t);
  const cond = { l: { t: early.t, col: early.col }, op: '=', r: { t: late.t, col: late.col } };
  if (j) { if (!j.conds.some((c) => c.l.t === cond.l.t && c.l.col === cond.l.col && c.r.col === cond.r.col)) j.conds.push(cond); }
  else { j = { table: late.t, type, conds: [cond] }; m.joins.push(j); }
  return j;
}

/** Junção entre duas tabelas (para o menu do diagrama). */
export const joinBetween = (m, x, y) => m.joins.find((j) => (j.table === x && j.conds.some((c) => c.l.t === y || c.r.t === y)) || (j.table === y && j.conds.some((c) => c.l.t === x || c.r.t === x))) || null;

/** Coloca as tabelas lado a lado (posição inicial). */
export function layoutTables(m, width = 190) {
  m.tables.forEach((t, i) => { t.x = 20 + i * width; t.y = 20 + (i % 2) * 10; });
}
