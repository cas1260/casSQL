// Designer de Tabela: modelo, validação e diff → T-SQL (puro, sem DOM, sem servidor).
// Modelo = metadados de scripting-meta.loadTable + por coluna {id, origName, description} + model.referencing (FKs de outras
// tabelas que apontam para esta) + model.description. O diff compara o modelo original com o atual e devolve instruções.
import { qn, q2, qs, wrapParens, normalizeTypeSpec, parseTypeSpec, bracketType, typeFamily, isSystemType } from './sql.js';
import * as TB from './scripting-table.js';
import { withDefaults } from './scripting-gen.js';

export const TYPES = ['bigint', 'binary(50)', 'bit', 'char(10)', 'date', 'datetime', 'datetime2(7)', 'datetimeoffset(7)', 'decimal(18,0)', 'float', 'image', 'int', 'money', 'nchar(10)', 'ntext', 'numeric(18,0)', 'nvarchar(50)', 'nvarchar(max)', 'real', 'smalldatetime', 'smallint', 'smallmoney', 'sql_variant', 'text', 'time(7)', 'timestamp', 'tinyint', 'uniqueidentifier', 'varbinary(50)', 'varbinary(max)', 'varchar(50)', 'varchar(max)', 'xml'];
const IDENTITY_OK = new Set(['tinyint', 'smallint', 'int', 'bigint', 'decimal', 'numeric']);
const NO_NULL_TYPES = new Set(['timestamp', 'rowversion']);

let seq = 0;
export const newId = () => 'c' + (++seq);

export const clone = (x) => JSON.parse(JSON.stringify(x));

export function blankColumn(over = {}) {
  return { id: newId(), origName: null, name: '', type: 'int', udt: false, typeSchema: null, nullable: true, identity: null, computed: null, collation: null, default: null, description: '', ...over };
}

/** Modelo a partir de scripting-meta.loadTable (+ referencing de loadReferencing). */
export function modelFromMeta(meta, referencing = []) {
  const m = clone(meta);
  const desc = (m.props || []).filter((p) => p.name === 'MS_Description');
  m.description = desc.find((p) => !p.column)?.value || '';
  m.columns = m.columns.map((c) => ({ ...c, id: newId(), origName: c.name, description: desc.find((p) => p.column === c.name)?.value || '' }));
  // Colunas geradas e removidas do Ledger não são editáveis: saem do modelo (original e atual, logo o diff não as apaga).
  if (m.ledger) {
    m.ledgerColumns = m.columns.filter((c) => c.generated || c.dropped).map((c) => c.origName);
    m.columns = m.columns.filter((c) => !c.generated && !c.dropped);
  }
  m.referencing = referencing;
  m.isNew = false;
  m.origSchema = m.schema; m.origName = m.name;
  return m;
}

export function newModel(schema = 'dbo', name = 'Tabela_1', dbCollation = null) {
  return {
    schema, name, isNew: true, origSchema: null, origName: null, dbCollation, columns: [], indexes: [], foreignKeys: [], checks: [], triggers: [], stats: [],
    props: [], perms: [], referencing: [], description: '',
  };
}

/** Colunas da PK (nomes atuais, na ordem das chaves). */
export const pkColumns = (m) => (m.indexes.find((i) => i.isPk)?.keys || []).map((k) => k.name);

/** Marca/desmarca a PK: lista de nomes de colunas (ordem da tabela). PK deixa as colunas NOT NULL. */
export function setPrimaryKey(m, names) {
  const old = m.indexes.find((i) => i.isPk);
  m.indexes = m.indexes.filter((i) => !i.isPk);
  if (!names.length) return m;
  const ordered = m.columns.filter((c) => names.includes(c.name)).map((c) => c.name);
  for (const c of m.columns) if (names.includes(c.name)) c.nullable = false;
  m.indexes.unshift({ name: old?.name || `PK_${m.name}`, clustered: old ? old.clustered : true, unique: true, isPk: true, isUq: false, disabled: false, filter: null, fillFactor: old?.fillFactor || 0, keys: ordered.map((n) => ({ name: n, desc: false })), includes: [] });
  return m;
}

/** Atualiza os nomes de colunas dentro de índices/FKs/checks-não (só nomes de colunas) quando uma coluna é renomeada. */
export function renameColumnRefs(m, from, to) {
  for (const ix of m.indexes) {
    for (const k of ix.keys) if (k.name === from) k.name = to;
    ix.includes = (ix.includes || []).map((n) => (n === from ? to : n));
  }
  for (const fk of m.foreignKeys) for (const c of fk.columns) if (c.name === from) c.name = to;
}

/** Remove referências a uma coluna excluída (índices, FKs). Devolve avisos. */
export function dropColumnRefs(m, name) {
  const notes = [];
  for (const ix of [...m.indexes]) {
    if (ix.keys.some((k) => k.name === name)) {
      ix.keys = ix.keys.filter((k) => k.name !== name);
      if (!ix.keys.length) { m.indexes = m.indexes.filter((i) => i !== ix); notes.push(`${ix.isPk ? 'A chave primária' : ix.isUq ? 'A chave exclusiva' : 'O índice'} ${ix.name} foi removido(a).`); }
    }
    ix.includes = (ix.includes || []).filter((n) => n !== name);
  }
  const before = m.foreignKeys.length;
  m.foreignKeys = m.foreignKeys.filter((f) => !f.columns.some((c) => c.name === name));
  if (m.foreignKeys.length !== before) notes.push('Relações de chave estrangeira que usavam a coluna foram removidas.');
  return notes;
}

// ---------------------------------------------------------------------------------------------
// Validação
// ---------------------------------------------------------------------------------------------
export function validateModel(m) {
  const errs = [];
  const cols = m.columns.filter((c) => c.name.trim() !== '' || c.origName);
  if (!String(m.name || '').trim()) errs.push('Informe o nome da tabela.');
  if (!cols.length) errs.push('A tabela precisa ter ao menos uma coluna.');
  const seen = new Set();
  for (const c of cols) {
    const n = c.name.trim();
    if (!n) { errs.push('Há uma coluna sem nome.'); continue; }
    if (seen.has(n.toLowerCase())) errs.push(`Nome de coluna duplicado: "${n}".`);
    seen.add(n.toLowerCase());
    const p = parseTypeSpec(c.type);
    if (!c.udt && !isSystemType(p.name)) errs.push(`Coluna "${n}": tipo de dados desconhecido "${c.type}".`);
    if (c.identity && !c.udt && !IDENTITY_OK.has(p.name)) errs.push(`Coluna "${n}": identidade só é permitida em tipos inteiros ou decimais sem casas.`);
    if (c.identity && c.nullable) errs.push(`Coluna "${n}": coluna de identidade não pode permitir nulos.`);
    if (c.identity && c.default) errs.push(`Coluna "${n}": coluna de identidade não pode ter valor padrão.`);
    if (c.computed && !String(c.computed.definition || '').trim()) errs.push(`Coluna "${n}": informe a fórmula da coluna computada.`);
    if (c.computed && c.identity) errs.push(`Coluna "${n}": coluna computada não pode ser identidade.`);
    if (['varchar', 'char', 'nvarchar', 'nchar', 'binary', 'varbinary', 'decimal', 'numeric', 'datetime2', 'time', 'datetimeoffset'].includes(p.name) && !c.udt && p.args.length === 0 && !c.computed) {
      errs.push(`Coluna "${n}": informe o tamanho/precisão do tipo ${p.name}.`);
    }
  }
  for (const n of m.ledgerColumns || []) seen.add(n.toLowerCase()); // um índice pode usá-las
  for (const ix of m.indexes) {
    if (!ix.name) errs.push('Há um índice/chave sem nome.');
    if (!ix.keys.length) errs.push(`O índice/chave ${ix.name} não tem colunas.`);
    for (const k of ix.keys) if (!seen.has(String(k.name).toLowerCase())) errs.push(`O índice/chave ${ix.name} usa a coluna inexistente "${k.name}".`);
  }
  if (m.indexes.filter((i) => i.clustered).length > 1) errs.push('Só pode haver um índice clusterizado por tabela.');
  const names = new Set();
  for (const n of [...m.indexes.filter((i) => i.isPk || i.isUq).map((i) => i.name), ...m.foreignKeys.map((f) => f.name), ...m.checks.map((c) => c.name), ...m.columns.filter((c) => c.default?.name).map((c) => c.default.name)]) {
    if (names.has(n.toLowerCase())) errs.push(`Nome de restrição duplicado: "${n}".`);
    names.add(n.toLowerCase());
  }
  for (const fk of m.foreignKeys) {
    if (!fk.columns.length || fk.columns.some((c) => !c.name || !c.refName)) errs.push(`A relação ${fk.name} precisa de colunas de origem e destino.`);
  }
  for (const ck of m.checks) if (!String(ck.definition || '').trim()) errs.push(`A restrição de verificação ${ck.name} não tem expressão.`);
  return errs;
}

// ---------------------------------------------------------------------------------------------
// Normalização para comparar
// ---------------------------------------------------------------------------------------------
export function normExpr(s) {
  let t = String(s ?? '').trim();
  for (;;) {
    const w = wrapParens(t);
    // wrapParens devolve igual quando já há parênteses externos que casam; aí tiramos um par
    if (t.startsWith('(') && t.endsWith(')') && w === t) t = t.slice(1, -1).trim(); else break;
  }
  return t.replace(/\s+/g, ' ').toLowerCase();
}
const colSig = (c) => JSON.stringify([normalizeTypeSpec(c.type), !!c.nullable, c.collation || null, c.identity ? [Number(c.identity.seed), Number(c.identity.inc)] : null, c.computed ? [normExpr(c.computed.definition), !!c.computed.persisted] : null]);
const id = (n) => n;
const disableSql = (t, ix) => `ALTER INDEX ${qn(ix.name)} ON ${q2(t.schema, t.name)} DISABLE`;
const keySig = (ix, m = id) => JSON.stringify([ix.name, !!ix.clustered, !!ix.unique, !!ix.isPk, !!ix.isUq, ix.keys.map((k) => [m(k.name).toLowerCase(), !!k.desc]), (ix.includes || []).map((n) => m(n).toLowerCase()), normExpr(ix.filter || ''), Number(ix.fillFactor) || 0, !!ix.disabled]);
const fkSig = (f, m = id) => JSON.stringify([f.name, f.refSchema, f.refTable, f.columns.map((c) => [m(c.name).toLowerCase(), c.refName.toLowerCase()]), f.onDelete || 0, f.onUpdate || 0, !!f.disabled]);
const ckSig = (c) => JSON.stringify([c.name, normExpr(c.definition), !!c.disabled]);
const dfSig = (d) => (d ? JSON.stringify([d.name || '', normExpr(d.definition)]) : '');

const isPk = (ix) => ix.isPk || ix.isUq;
const dfStmt = (tm, table, c) => TB.defaultSql(tm, { name: c.name, default: { name: c.default.name || `DF_${table}_${c.name}`, definition: c.default.definition } });

// ---------------------------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------------------------
const stripSet = (list) => list.filter((s) => !/^SET (ANSI_NULLS|QUOTED_IDENTIFIER)/.test(s));

export function createStatements(m, o = {}) {
  const meta = toMeta(m);
  const opts = withDefaults({ includeUse: false, headers: false, collation: true, permissions: false, statistics: false, triggers: false, ...o });
  return stripSet(TB.scriptTableCreate(meta, null, opts));
}

/** Modelo → meta aceito pelos geradores (descarta linhas em branco, monta props de descrição). */
export function toMeta(m) {
  const t = clone(m);
  t.columns = t.columns.filter((c) => c.name.trim() !== '');
  t.props = [];
  if (m.description) t.props.push({ column: null, name: 'MS_Description', value: m.description });
  for (const c of t.columns) if (c.description) t.props.push({ column: c.name, name: 'MS_Description', value: c.description });
  return t;
}

const fullName = (m) => q2(m.schema, m.name);
const origFull = (m) => q2(m.origSchema || m.schema, m.origName || m.name);

function extProp(op, schema, table, value, column) {
  const base = `@name=N'MS_Description'` + (op === 'drop' ? '' : `, @value=${qs(value)}`) + `, @level0type=N'SCHEMA',@level0name=${qs(schema)}, @level1type=N'TABLE',@level1name=${qs(table)}`;
  return `EXEC sys.sp_${op}extendedproperty ${base}` + (column ? `, @level2type=N'COLUMN',@level2name=${qs(column)}` : '');
}

function descriptionStatements(orig, cur, table) {
  const out = [];
  const one = (a, b, column) => {
    const x = a || '', y = b || '';
    if (x === y) return;
    if (!x) out.push(extProp('add', cur.schema, table, y, column));
    else if (!y) out.push(extProp('drop', cur.schema, table, null, column));
    else out.push(extProp('update', cur.schema, table, y, column));
  };
  one(orig?.description, cur.description, null);
  for (const c of cur.columns.filter((x) => x.name.trim())) {
    const o = orig?.columns.find((x) => x.id === c.id);
    one(o?.description, c.description, c.name);
  }
  return out;
}

/** Posições relativas das colunas que continuam existindo mudaram? */
function reordered(orig, cur) {
  const keep = cur.columns.filter((c) => c.origName && orig.columns.some((o) => o.id === c.id));
  const seqOrig = orig.columns.filter((o) => keep.some((c) => c.id === o.id)).map((o) => o.id);
  return keep.some((c, i) => c.id !== seqOrig[i]);
}

/** Existe coluna nova antes de uma coluna existente (ADD só acrescenta no fim)? */
function insertedInMiddle(cur) {
  let seenNew = false;
  for (const c of cur.columns.filter((x) => x.name.trim())) {
    if (!c.origName) seenNew = true; else if (seenNew) return true;
  }
  return false;
}

/** Retorna {statements, rebuild, reasons}. orig = null → tabela nova. */
export function diffTable(orig, cur, o = {}) {
  cur = clone(cur);
  cur.columns = cur.columns.filter((c) => c.name.trim() !== '' || c.origName);
  if (!orig) return { statements: createStatements(cur, o), rebuild: false, reasons: [], isNew: true };

  const reasons = [];
  const origIds = new Map(orig.columns.map((c) => [c.id, c]));
  const byId = new Map(cur.columns.map((c) => [c.id, c]));
  const removed = orig.columns.filter((c) => !byId.has(c.id));
  const added = cur.columns.filter((c) => !origIds.has(c.id));
  const kept = cur.columns.filter((c) => origIds.has(c.id));

  if (reordered(orig, cur)) reasons.push('A ordem das colunas foi alterada.');
  if (insertedInMiddle(cur)) reasons.push('Uma coluna foi inserida antes de colunas existentes.');
  for (const c of kept) {
    const a = origIds.get(c.id);
    if (!!a.identity !== !!c.identity || (a.identity && c.identity && (Number(a.identity.seed) !== Number(c.identity.seed) || Number(a.identity.inc) !== Number(c.identity.inc)))) reasons.push(`A especificação de identidade de "${c.name}" foi alterada.`);
    if (!!a.computed !== !!c.computed || (a.computed && c.computed && (normExpr(a.computed.definition) !== normExpr(c.computed.definition) || !!a.computed.persisted !== !!c.computed.persisted))) reasons.push(`A coluna computada "${c.name}" foi alterada.`);
  }
  if (reasons.length) return rebuildStatements(orig, cur, o, reasons);

  const st = [];
  const T = origFull(orig);
  const toOrig = (n) => cur.columns.find((c) => c.name === n)?.origName ?? n;
  const sameIx = (a, b) => keySig(a) === keySig(b, toOrig);
  const sameFk = (a, b) => fkSig(a) === fkSig(b, toOrig);
  const renamedTable = orig.origName && (orig.name !== cur.name || orig.schema !== cur.schema);

  // 1) remove restrições/índices alterados ou excluídos (antes de mexer nas colunas)
  const dropFk = orig.foreignKeys.filter((f) => !cur.foreignKeys.some((g) => sameFk(f, g)));
  for (const f of dropFk) st.push(`ALTER TABLE ${T} DROP CONSTRAINT ${qn(f.name)}`);
  const dropCk = orig.checks.filter((c) => !cur.checks.some((d) => ckSig(d) === ckSig(c)));
  for (const c of dropCk) st.push(`ALTER TABLE ${T} DROP CONSTRAINT ${qn(c.name)}`);
  // o servidor recusa ALTER COLUMN em coluna de chave ou índice: tira antes e recria depois
  const altered = kept.map((c) => [origIds.get(c.id), c]).filter(([a, c]) => !c.computed && (normalizeTypeSpec(a.type) !== normalizeTypeSpec(c.type) || (c.collation || null) !== (a.collation || null) || (a.nullable && !c.nullable)));
  const usesAny = (i, cols) => cols.some((r) => i.keys.some((k) => k.name === r.name) || (i.includes || []).includes(r.name));
  const recreated = orig.indexes.filter((i) => usesAny(i, altered.map(([a]) => a)));
  const dropIx = orig.indexes.filter((i) => !cur.indexes.some((j) => sameIx(i, j)) || usesAny(i, removed) || recreated.includes(i));
  for (const i of dropIx) st.push(isPk(i) ? `ALTER TABLE ${T} DROP CONSTRAINT ${qn(i.name)}` : `DROP INDEX ${qn(i.name)} ON ${T}`);
  // defaults: removidos, alterados, ou de colunas que serão excluídas/alteradas (tipo)
  const dfDropped = [];
  for (const a of orig.columns) {
    if (!a.default) continue;
    const c = byId.get(a.id);
    if (!c || dfSig(c.default) !== dfSig(a.default) || normalizeTypeSpec(c.type) !== normalizeTypeSpec(a.type)) { st.push(`ALTER TABLE ${T} DROP CONSTRAINT ${qn(a.default.name)}`); dfDropped.push(a.id); }
  }

  // 2) exclui colunas
  for (const r of removed) st.push(`ALTER TABLE ${T} DROP COLUMN ${qn(r.name)}`);

  // 3) renomeia colunas
  for (const c of kept) {
    const a = origIds.get(c.id);
    if (a.name !== c.name) st.push(`EXECUTE sp_rename ${qs(`${orig.origSchema || orig.schema}.${orig.origName || orig.name}.${a.name}`)}, ${qs(c.name)}, N'COLUMN'`);
  }

  // 4) altera tipo/nulidade/collation (nome novo)
  for (const c of kept) {
    const a = origIds.get(c.id);
    if (c.computed) continue;
    const typeChanged = normalizeTypeSpec(a.type) !== normalizeTypeSpec(c.type) || (c.collation || null) !== (a.collation || null);
    if (typeChanged || !!a.nullable !== !!c.nullable) {
      let line = `ALTER TABLE ${T} ALTER COLUMN ${qn(c.name)} ${TB.columnTypeSql(c)}`;
      if (c.collation && c.collation !== orig.dbCollation) line += ` COLLATE ${c.collation}`;
      line += c.nullable ? ' NULL' : ' NOT NULL';
      st.push(line);
    }
  }

  // 5) adiciona colunas (no fim)
  for (const c of added) {
    st.push(`ALTER TABLE ${T} ADD ${TB.columnLine(c, withDefaults({ collation: true }), cur.dbCollation).trim()}`);
  }

  // 6) adiciona defaults, chaves, índices, checks e FKs
  const hasDf = (c) => c.default && c.default.definition !== '' && c.default.definition != null;
  for (const c of cur.columns) {
    const a = origIds.get(c.id);
    if (!hasDf(c)) continue;
    if (!a || !a.default || dfDropped.includes(c.id)) st.push(dfStmt({ schema: orig.origSchema || orig.schema, name: orig.origName || orig.name }, cur.name, c));
  }
  const addIx = cur.indexes.filter((i) => !orig.indexes.some((j) => sameIx(j, i)) || recreated.some((j) => sameIx(j, i)));
  const tm = { schema: orig.origSchema || orig.schema, name: orig.origName || orig.name };
  for (const i of addIx) {
    st.push(isPk(i) ? TB.keySql(tm, i) : TB.indexSql(tm, i));
    if (i.disabled) st.push(disableSql(tm, i));
  }
  for (const c of cur.checks.filter((c) => !orig.checks.some((d) => ckSig(d) === ckSig(c)))) st.push(TB.checkSql(tm, c));
  for (const f of cur.foreignKeys.filter((f) => !orig.foreignKeys.some((g) => sameFk(g, f)))) st.push(TB.foreignKeySql(tm, f));

  // 7) descrições
  st.push(...descriptionStatements(orig, { ...cur, schema: orig.origSchema || orig.schema }, orig.origName || orig.name).map((s) => s));

  // 8) renomear tabela por último
  if (renamedTable) {
    if (orig.schema !== cur.schema && orig.origSchema !== cur.schema) st.push(`ALTER SCHEMA ${qn(cur.schema)} TRANSFER ${T}`);
    if (orig.origName !== cur.name) st.push(`EXECUTE sp_rename ${qs(`${cur.schema}.${orig.origName}`)}, ${qs(cur.name)}, N'OBJECT'`);
  }
  if (orig.ledger?.type === 1 && st.length) refuseLedger(orig, ['O histórico de uma tabela Ledger não aceita alterações.']);
  return { statements: st, rebuild: false, reasons: [] };
}

function refuseLedger(orig, reasons) {
  throw new Error(`A tabela ${origFull(orig)} é uma tabela Ledger e não pode ser recriada pelo Design. Motivo(s): ${reasons.join(' ')} Faça a mudança por T-SQL.`);
}

/** Recria a tabela (como o SSMS): Tmp_ → copia → remove → renomeia → recria restrições. */
export function rebuildStatements(orig, cur, o, reasons) {
  if (orig.ledger) refuseLedger(orig, reasons);
  const st = [];
  const schema = orig.origSchema || orig.schema;
  const oldName = orig.origName || orig.name;
  const tmp = `Tmp_${oldName}`;
  const tm = { schema, name: tmp };
  const origIds = new Map(orig.columns.map((c) => [c.id, c]));
  const meta = toMeta(cur);
  // CREATE TABLE temporária só com colunas (restrições vêm depois do rename)
  const cols = meta.columns;
  const lines = cols.map((c) => TB.columnLine(c, withDefaults({ collation: true }), cur.dbCollation));
  const lob = cols.some((c) => !c.computed && (/\(max\)$/i.test(c.type) || ['text', 'ntext', 'image', 'xml'].includes(parseTypeSpec(c.type).name)));
  st.push(`CREATE TABLE ${q2(schema, tmp)}(\n${lines.join(',\n')}\n) ON [PRIMARY]` + (lob ? ' TEXTIMAGE_ON [PRIMARY]' : ''));
  // copia dados
  const copy = [];
  for (const c of cols) {
    if (c.computed) continue;
    const a = origIds.get(c.id);
    if (a && !a.computed) copy.push({ to: c.name, from: qn(a.name) });
    else if (!a && !c.nullable && c.default?.definition) copy.push({ to: c.name, from: wrapParens(c.default.definition) });
  }
  if (copy.length) {
    const hasIdentity = cols.some((c) => c.identity && copy.some((x) => x.to === c.name));
    if (hasIdentity) st.push(`SET IDENTITY_INSERT ${q2(schema, tmp)} ON`);
    st.push(`IF EXISTS(SELECT * FROM ${q2(schema, oldName)})\n\t EXEC('INSERT INTO ${q2(schema, tmp).replace(/'/g, "''")} (${copy.map((x) => qn(x.to)).join(', ').replace(/'/g, "''")})\n\t\tSELECT ${copy.map((x) => x.from).join(', ').replace(/'/g, "''")} FROM ${q2(schema, oldName).replace(/'/g, "''")}')`);
    if (hasIdentity) st.push(`SET IDENTITY_INSERT ${q2(schema, tmp)} OFF`);
  }
  // remove FKs que apontam para a tabela e a própria tabela
  const refs = orig.referencing || [];
  for (const r of refs) st.push(`ALTER TABLE ${q2(r.parentSchema, r.parentTable)} DROP CONSTRAINT ${qn(r.name)}`);
  st.push(`DROP TABLE ${q2(schema, oldName)}`);
  st.push(`EXECUTE sp_rename ${qs(`${schema}.${tmp}`)}, ${qs(cur.name)}, N'OBJECT'`);
  const tf = { schema, name: cur.name };
  if (cur.schema !== schema) st.push(`ALTER SCHEMA ${qn(cur.schema)} TRANSFER ${q2(schema, cur.name)}`);
  const tn = { schema: cur.schema, name: cur.name };
  void tf;
  for (const c of cols) if (c.default?.definition) st.push(dfStmt(tn, cur.name, c));
  for (const i of cur.indexes.filter(isPk)) st.push(TB.keySql(tn, i));
  for (const i of cur.indexes.filter((x) => !isPk(x))) st.push(TB.indexSql(tn, i));
  for (const i of cur.indexes.filter((x) => x.disabled)) st.push(disableSql(tn, i));
  for (const c of cur.checks) st.push(TB.checkSql(tn, c));
  for (const f of cur.foreignKeys) st.push(TB.foreignKeySql(tn, f));
  // recria FKs de outras tabelas (se as colunas ainda existem)
  const nameNow = (n) => { const c = cur.columns.find((x) => origIds.get(x.id)?.name === n); return c ? c.name : null; };
  for (const r of refs) {
    const mapped = r.columns.map((c) => ({ name: c.name, refName: nameNow(c.refName) }));
    if (mapped.some((c) => !c.refName)) { st.push(`/* A relação ${qn(r.name)} de ${q2(r.parentSchema, r.parentTable)} não foi recriada: a coluna referenciada não existe mais. */`); continue; }
    st.push(TB.foreignKeySql({ schema: r.parentSchema, name: r.parentTable }, { ...r, refSchema: cur.schema, refTable: cur.name, columns: mapped }));
  }
  st.push(...descriptionStatements(null, cur, cur.name));
  return { statements: st, rebuild: true, reasons };
}

/** Script legível (modo "Gerar Script de Alteração"): lotes com GO e transação, como o SSMS. */
export function changeScript(statements, { rebuild = false, reasons = [] } = {}) {
  if (!statements.length) return '/* Nenhuma alteração a aplicar. */\n';
  const head = rebuild ? `/* Para evitar possível perda de dados, a tabela será recriada.\n   Motivo(s): ${reasons.join(' ')} */\n` : '';
  const body = statements.map((s) => s.replace(/\s+$/, '') + '\nGO\n').join('');
  return `${head}SET XACT_ABORT ON\nGO\nBEGIN TRANSACTION\nGO\n${body}COMMIT\n`;
}

/** Lote único executável: transação com TRY/CATCH (desfaz tudo em caso de erro). */
export function executableBatch(statements) {
  const body = statements.map((s) => s.replace(/\s+$/, '').replace(/;$/, '') + ';').join('\n');
  return `SET XACT_ABORT ON;\nBEGIN TRY\nBEGIN TRANSACTION;\n${body}\nCOMMIT TRANSACTION;\nEND TRY\nBEGIN CATCH\nIF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;\nTHROW;\nEND CATCH`;
}

export { typeFamily, bracketType };

/** Pares de FKs de outras tabelas que apontam para a tabela (para recriação). */
export async function loadReferencing(server, db, schema, name) {
  const { studio } = await import('./studio.js');
  const rows = await studio.query(server, `SELECT fk.name, SCHEMA_NAME(po.schema_id) AS ps, po.name AS pn, fk.delete_referential_action AS od, fk.update_referential_action AS ou, fk.is_disabled, fk.is_not_trusted, fkc.constraint_column_id AS cid, pc.name AS pcol, rc.name AS rcol FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id JOIN sys.objects po ON po.object_id = fk.parent_object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id WHERE fk.referenced_object_id = OBJECT_ID(${qs(q2(schema, name))}) AND fk.parent_object_id <> fk.referenced_object_id ORDER BY fk.name, fkc.constraint_column_id`, { db });
  const m = new Map();
  for (const r of rows) {
    if (!m.has(r.name)) m.set(r.name, { name: r.name, parentSchema: r.ps, parentTable: r.pn, onDelete: Number(r.od) || 0, onUpdate: Number(r.ou) || 0, disabled: r.is_disabled === '1', notTrusted: r.is_not_trusted === '1', columns: [] });
    m.get(r.name).columns.push({ name: r.pcol, refName: r.rcol });
  }
  return [...m.values()];
}

/** "nvarchar(100)" → {base:'nvarchar', length:'100', precision:null, scale:null}. */
export function typeParts(spec) {
  const p = parseTypeSpec(spec);
  const base = p.udt ? (p.schema ? `${p.schema}.${p.name}` : p.name) : p.name;
  const [a, b] = p.args;
  if (['char', 'varchar', 'nchar', 'nvarchar', 'binary', 'varbinary'].includes(p.name)) return { base, length: a ?? null, precision: null, scale: null };
  if (['decimal', 'numeric'].includes(p.name)) return { base, length: null, precision: a ?? null, scale: b ?? null };
  if (['datetime2', 'time', 'datetimeoffset'].includes(p.name)) return { base, length: null, precision: null, scale: a ?? null };
  if (p.name === 'float') return { base, length: null, precision: a ?? null, scale: null };
  return { base, length: null, precision: null, scale: null };
}

const DEFAULT_ARGS = { char: '10', varchar: '50', nchar: '10', nvarchar: '50', binary: '50', varbinary: '50', decimal: '18,0', numeric: '18,0', datetime2: '7', time: '7', datetimeoffset: '7' };

/** Troca o tipo-base mantendo o que fizer sentido: "int" → "varchar(50)". */
export function changeBaseType(spec, base) {
  const b = String(base).trim();
  const lower = b.toLowerCase();
  if (!isSystemType(lower)) return b;
  const old = typeParts(spec);
  const sameFamily = typeFamily(old.base) === typeFamily(lower);
  const a = DEFAULT_ARGS[lower];
  if (!a) return lower;
  if (sameFamily && (old.length || old.precision || old.scale)) {
    if (['decimal', 'numeric'].includes(lower)) return `${lower}(${old.precision || 18},${old.scale || 0})`;
    return `${lower}(${old.length || old.scale || a})`;
  }
  return `${lower}(${a})`;
}

/** Monta o tipo a partir das partes (valores vazios usam o padrão). */
export function buildType({ base, length, precision, scale }) {
  const lower = String(base).toLowerCase();
  if (!isSystemType(lower)) return base;
  if (['char', 'varchar', 'nchar', 'nvarchar', 'binary', 'varbinary'].includes(lower)) return `${lower}(${String(length || '').trim() || DEFAULT_ARGS[lower]})`;
  if (['decimal', 'numeric'].includes(lower)) return `${lower}(${precision || 18},${scale || 0})`;
  if (['datetime2', 'time', 'datetimeoffset'].includes(lower)) return `${lower}(${scale ?? 7})`;
  if (lower === 'float' && precision) return `float(${precision})`;
  return lower;
}

/** Tipos cuja nulidade/identidade a UI deve restringir. */
export const canIdentity = (spec) => { const p = parseTypeSpec(spec); return ['tinyint', 'smallint', 'int', 'bigint', 'decimal', 'numeric'].includes(p.name); };
