// Diagramas de banco de dados: modelo, layout, geometria das relações e (de)serialização. Puro, sem DOM.
// Diagrama = {version:1, zoom, view:'columns'|'standard'|'keys'|'name', tables:[{schema, name, x, y, view?}]}
import { qn, q2 } from './sql.js';

export const VIEWS = [['standard', 'Padrão'], ['columns', 'Nomes de Colunas'], ['keys', 'Chaves'], ['name', 'Somente Nome']];
export const BOX_W = 200, HEAD_H = 22, ROW_H = 17;
export const SUPPORT_TABLE = 'cas_diagrams';
export const DIAGRAM_SCHEMA = 'dbo';

export const keyOf = (t) => `${t.schema || 'dbo'}.${t.name}`;
export const newDiagram = () => ({ version: 1, zoom: 1, view: 'standard', tables: [] });

export function serialize(d) {
  return JSON.stringify({ version: 1, zoom: d.zoom, view: d.view, tables: d.tables.map((t) => ({ schema: t.schema, name: t.name, x: Math.round(t.x), y: Math.round(t.y), view: t.view || null })) });
}

export function deserialize(text) {
  let o;
  try { o = JSON.parse(text); } catch { throw new Error('O diagrama salvo está corrompido (JSON inválido).'); }
  if (!o || !Array.isArray(o.tables)) throw new Error('O diagrama salvo não tem o formato esperado.');
  return {
    version: 1, zoom: Number(o.zoom) > 0 ? Number(o.zoom) : 1, view: VIEWS.some(([k]) => k === o.view) ? o.view : 'standard',
    tables: o.tables.filter((t) => t && t.name).map((t) => ({ schema: t.schema || 'dbo', name: String(t.name), x: Number(t.x) || 0, y: Number(t.y) || 0, view: t.view || null })),
  };
}

/** Colunas exibidas segundo o modo. cols = [{name, type, nullable, pk, fk}] */
export function visibleColumns(cols, view) {
  if (view === 'name') return [];
  if (view === 'keys') return cols.filter((c) => c.pk || c.fk);
  return cols;
}

export const boxHeight = (cols, view) => HEAD_H + visibleColumns(cols, view).length * ROW_H + (view === 'name' ? 0 : 4);

/** Rótulo de coluna: Padrão = "Nome (tipo, nulo)"; Nomes de Colunas = só o nome. */
export function columnLabel(c, view) {
  if (view !== 'standard') return c.name;
  return `${c.name}  ${c.type}${c.nullable ? ', nulo' : ''}`;
}

/** Layout em camadas pelas FKs: tabelas referenciadas (pai) na coluna da esquerda, filhas à direita. edges = [{from, to}] (from tem FK para to). */
export function autoLayout(keys, edges, heights = {}, opts = {}) {
  const gapX = opts.gapX ?? 90, gapY = opts.gapY ?? 30, margin = opts.margin ?? 30;
  const set = new Set(keys);
  const deps = new Map(keys.map((k) => [k, new Set()]));
  for (const e of edges) if (e.from !== e.to && set.has(e.from) && set.has(e.to)) deps.get(e.from).add(e.to);
  // profundidade = maior cadeia até um pai (ciclos cortados)
  const depth = new Map();
  const visiting = new Set();
  const dp = (k) => {
    if (depth.has(k)) return depth.get(k);
    if (visiting.has(k)) return 0;
    visiting.add(k);
    let d = 0;
    for (const p of deps.get(k)) d = Math.max(d, dp(p) + 1);
    visiting.delete(k);
    depth.set(k, d);
    return d;
  };
  keys.forEach(dp);
  const layers = [];
  for (const k of [...keys].sort()) { const d = depth.get(k); (layers[d] ||= []).push(k); }
  const pos = new Map();
  let x = margin;
  for (const layer of layers) {
    if (!layer) continue;
    let y = margin;
    for (const k of layer) { pos.set(k, { x, y }); y += (heights[k] ?? 120) + gapY; }
    x += (opts.width ?? BOX_W) + gapX;
  }
  return pos;
}

/** Âncora de uma coluna dentro da caixa. */
export function colY(t, cols, view, name) {
  const vis = visibleColumns(cols, view);
  const i = vis.findIndex((c) => c.name === name);
  return t.y + HEAD_H + (i < 0 ? 0 : i) * ROW_H + ROW_H / 2 + 2;
}

/** Caminho ortogonal da FK (filha → pai). Devolve {d, a:{x,y,dir}, b:{x,y,dir}} em coordenadas do diagrama.
 *  a = ponta na tabela filha (∞), b = ponta na tabela pai (chave). */
export function relationPath(child, parent, ya, yb, w = BOX_W) {
  const cx = child.x, px = parent.x;
  if (child === parent) {
    const x = child.x + w, y1 = ya, y2 = yb + 8;
    return { d: `M${x},${y1} h24 V${y2} h-24`, a: { x, y: y1, dir: 1 }, b: { x, y: y2, dir: 1 } };
  }
  if (cx + w + 30 <= px) { // filha à esquerda do pai
    const x1 = cx + w, x2 = px, mid = (x1 + x2) / 2;
    return { d: `M${x1},${ya} H${mid} V${yb} H${x2}`, a: { x: x1, y: ya, dir: 1 }, b: { x: x2, y: yb, dir: -1 } };
  }
  if (px + w + 30 <= cx) { // filha à direita do pai
    const x1 = cx, x2 = px + w, mid = (x1 + x2) / 2;
    return { d: `M${x1},${ya} H${mid} V${yb} H${x2}`, a: { x: x1, y: ya, dir: -1 }, b: { x: x2, y: yb, dir: 1 } };
  }
  // sobrepostas na horizontal: contorna pela direita
  const x = Math.max(cx, px) + w + 28;
  return { d: `M${cx + w},${ya} H${x} V${yb} H${px + w}`, a: { x: cx + w, y: ya, dir: 1 }, b: { x: px + w, y: yb, dir: 1 } };
}

/** Marcas das pontas: pé de galinha/∞ na filha e chave (círculo) no pai. Devolve strings de path SVG. */
export function endMarks(rel) {
  const { a, b } = rel;
  const fk = `M${a.x},${a.y} l${a.dir * 10},-6 M${a.x},${a.y} l${a.dir * 10},6 M${a.x},${a.y} h${a.dir * 10}`;
  const key = `M${b.x + b.dir * 4},${b.y} m-4,0 a4,4 0 1,0 8,0 a4,4 0 1,0 -8,0`;
  return { fk, key };
}

// ---------------------------------------------------------------------------------------------
// T-SQL
// ---------------------------------------------------------------------------------------------
export const supportExistsSql = () => `SELECT CASE WHEN OBJECT_ID(N'${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)}') IS NULL THEN 0 ELSE 1 END AS e`;
export const createSupportSql = () => `CREATE TABLE ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)}(\n\t[name] [nvarchar](128) NOT NULL,\n\t[definition] [nvarchar](max) NULL,\n\t[modified] [datetime2](7) NULL,\n CONSTRAINT [PK_cas_diagrams] PRIMARY KEY CLUSTERED ([name] ASC)\n)`;
export const listSql = () => `SELECT [name], CONVERT(nvarchar(30), [modified], 120) AS modified FROM ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} ORDER BY [name]`;
export const loadSql = (name) => `SELECT [definition] FROM ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} WHERE [name] = ${qsq(name)}`;
export const deleteSql = (name) => `DELETE FROM ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} WHERE [name] = ${qsq(name)}`;
const qsq = (s) => "N'" + String(s).replace(/'/g, "''") + "'";
/** Grava (insere ou atualiza) o diagrama numa transação curta. */
export const saveSql = (name, json) => `IF EXISTS (SELECT 1 FROM ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} WHERE [name] = ${qsq(name)})\n  UPDATE ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} SET [definition] = ${qsq(json)}, [modified] = SYSDATETIME() WHERE [name] = ${qsq(name)}\nELSE\n  INSERT INTO ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} ([name], [definition], [modified]) VALUES (${qsq(name)}, ${qsq(json)}, SYSDATETIME())`;
export const renameSql = (from, to) => `UPDATE ${q2(DIAGRAM_SCHEMA, SUPPORT_TABLE)} SET [name] = ${qsq(to)}, [modified] = SYSDATETIME() WHERE [name] = ${qsq(from)}`;

/** ALTER TABLE ... ADD CONSTRAINT FK para uma relação criada no diagrama. rel = {name, child:{schema,name}, parent:{schema,name}, columns:[{child, parent}], onDelete, onUpdate} */
export function addForeignKeySql(rel) {
  const act = ['', ' ON DELETE CASCADE', ' ON DELETE SET NULL', ' ON DELETE SET DEFAULT'];
  const upd = ['', ' ON UPDATE CASCADE', ' ON UPDATE SET NULL', ' ON UPDATE SET DEFAULT'];
  void upd;
  return `ALTER TABLE ${q2(rel.child.schema, rel.child.name)} WITH CHECK ADD CONSTRAINT ${qn(rel.name)} FOREIGN KEY (${rel.columns.map((c) => qn(c.child)).join(', ')}) REFERENCES ${q2(rel.parent.schema, rel.parent.name)} (${rel.columns.map((c) => qn(c.parent)).join(', ')})`
    + (rel.onUpdate ? ` ON UPDATE ${['', 'CASCADE', 'SET NULL', 'SET DEFAULT'][rel.onUpdate]}` : '') + (rel.onDelete ? act[rel.onDelete] : '');
}

/** Nome padrão FK_<filha>_<pai>. */
export const defaultFkName = (child, parent, existing = []) => {
  const base = `FK_${child}_${parent}`;
  let n = base, i = 1;
  while (existing.includes(n)) n = `${base}_${++i}`;
  return n;
};

/** Zoom permitido (passos do SSMS: 10%…200%). */
export const ZOOMS = [0.25, 0.4, 0.5, 0.6, 0.75, 0.85, 1, 1.25, 1.5, 2];
export const nextZoom = (z, dir) => { const i = ZOOMS.reduce((b, v, k) => (Math.abs(v - z) < Math.abs(ZOOMS[b] - z) ? k : b), 0); return ZOOMS[Math.max(0, Math.min(ZOOMS.length - 1, i + dir))]; };
