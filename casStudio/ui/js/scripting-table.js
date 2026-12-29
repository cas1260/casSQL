// Geradores puros de T-SQL de tabela (CREATE TABLE completo, constraints, índices, gatilhos, propriedades,
// permissões) a partir de metadados já lidos. Meta da tabela (montada por scripting-meta.js):
//   {schema, name, dbCollation, columns:[{name, type, typeSchema, udt, nullable, identity:{seed,inc}|null,
//    computed:{definition|null, persisted}|null, collation, default:{name, definition}|null}],
//    indexes:[{name, clustered, unique, isPk, isUq, disabled, filter, fillFactor, keys:[{name, desc}], includes:[n]}],
//    foreignKeys:[{name, refSchema, refTable, onDelete, onUpdate, disabled, notTrusted, columns:[{name, refName}]}],
//    checks:[{name, definition, disabled, notTrusted}], triggers:[{name, definition, disabled}],
//    stats:[{name, columns:[n], filter}], props:[{column, name, value}], perms:[{grantee, permission, state, column}]}
import { qn, q2, qs, bracketType, wrapParens, parseTypeSpec } from './sql.js';
import { frame, joinBatches } from './scripting-gen.js';

const T = '\t';
export const FK_ACTION = ['', 'CASCADE', 'SET NULL', 'SET DEFAULT'];
export const IDX_WITH = 'PAD_INDEX = OFF, STATISTICS_NORECOMPUTE = OFF, SORT_IN_TEMPDB = OFF, DROP_EXISTING = OFF, ONLINE = OFF, ALLOW_ROW_LOCKS = ON, ALLOW_PAGE_LOCKS = ON, OPTIMIZE_FOR_SEQUENTIAL_KEY = OFF';
const KEY_WITH = 'PAD_INDEX = OFF, STATISTICS_NORECOMPUTE = OFF, IGNORE_DUP_KEY = OFF, ALLOW_ROW_LOCKS = ON, ALLOW_PAGE_LOCKS = ON, OPTIMIZE_FOR_SEQUENTIAL_KEY = OFF';

const hasMax = (c) => /\(max\)$/i.test(c.type || '') || ['text', 'ntext', 'image', 'xml'].includes(parseTypeSpec(c.type).name);

/** Texto do tipo de uma coluna, como o SSMS ([int], [nvarchar](100), [dbo].[tpNome]). */
export function columnTypeSql(c) {
  if (c.udt) return q2(c.typeSchema || 'dbo', parseTypeSpec(c.type).name || c.type);
  return bracketType(c.type);
}

// sys.columns.generated_always_type → [sintaxe, nome que o servidor dá à coluna quando ela é omitida]
const GENERATED = {
  5: ['TRANSACTION_ID START', 'ledger_start_transaction_id'],
  6: ['TRANSACTION_ID END', 'ledger_end_transaction_id'],
  7: ['SEQUENCE_NUMBER START', 'ledger_start_sequence_number'],
  8: ['SEQUENCE_NUMBER END', 'ledger_end_sequence_number'],
};
const serverColumn = (c) => c.hidden && GENERATED[c.generated]?.[1] === c.name;

function ledgerWith({ type, history, view }) {
  const v = view ? `LEDGER_VIEW = ${q2(view.schema, view.name)}` : '';
  if (type === 3) return `WITH (LEDGER = ON (APPEND_ONLY = ON${v && ', ' + v}))`;
  const h = history ? ` (HISTORY_TABLE = ${q2(history.schema, history.name)})` : '';
  return `WITH (SYSTEM_VERSIONING = ON${h}, LEDGER = ON${v && ` (${v})`})`;
}

/** Linha de coluna dentro do CREATE TABLE (sem a vírgula final). */
export function columnLine(c, o, dbCollation) {
  if (c.computed) {
    const def = c.computed.definition;
    return `${T}${qn(c.name)}  AS ${wrapParens(def)}` + (c.computed.persisted ? ' PERSISTED' : '');
  }
  let s = `${T}${qn(c.name)} ${columnTypeSql(c)}`;
  if (o.collation && c.collation && c.collation !== dbCollation) s += ` COLLATE ${c.collation}`;
  if (c.identity) s += ` IDENTITY(${c.identity.seed},${c.identity.inc})`;
  s += c.nullable ? ' NULL' : ' NOT NULL';
  return s;
}

const keyCols = (cols) => cols.map((k) => `${T}${qn(k.name)} ${k.desc ? 'DESC' : 'ASC'}`).join(',\n');

/** CONSTRAINT dentro do CREATE TABLE para PK/UNIQUE. */
export function inlineKey(ix) {
  const kind = ix.isPk ? 'PRIMARY KEY' : 'UNIQUE';
  const cl = ix.clustered ? 'CLUSTERED' : 'NONCLUSTERED';
  const ff = ix.fillFactor ? `, FILLFACTOR = ${ix.fillFactor}` : '';
  return ` CONSTRAINT ${qn(ix.name)} ${kind} ${cl} \n(\n${keyCols(ix.keys)}\n)WITH (${KEY_WITH.replace('IGNORE_DUP_KEY = OFF', 'IGNORE_DUP_KEY = OFF' + ff)}) ON [PRIMARY]`;
}

/** CREATE TABLE completo. Colunas computadas sem fórmula conhecida são omitidas (aviso em comentário). */
export function createTableSql(t, o) {
  if (t.ledger?.type === 1) throw new Error(`A tabela ${q2(t.schema, t.name)} é o histórico de uma tabela Ledger: ela é criada junto com a tabela principal. Gere o script da tabela principal.`);
  const lines = [];
  const skipped = [];
  // Ledger recusa ALTER TABLE de restrições: DEFAULT, CHECK e FK vão dentro do CREATE TABLE.
  for (const c of t.columns) {
    if (c.computed && !c.computed.definition) { skipped.push(c.name); continue; }
    if (serverColumn(c) || c.dropped) continue;
    const df = t.ledger && o.defaults && c.default ? ` CONSTRAINT ${qn(c.default.name)} DEFAULT ${wrapParens(c.default.definition)}` : '';
    let line = columnLine(c, o, t.dbCollation);
    // fora de columnLine, que o Design também usa
    if (c.generated) line = line.replace(/( NOT NULL| NULL)$/, ` GENERATED ALWAYS AS ${GENERATED[c.generated][0]}${c.hidden ? ' HIDDEN' : ''}$1`);
    lines.push(line + df);
  }
  if (o.primaryKeys) for (const ix of t.indexes.filter((i) => i.isPk)) lines.push(inlineKey(ix));
  if (o.uniqueKeys) for (const ix of t.indexes.filter((i) => i.isUq)) lines.push(inlineKey(ix));
  if (t.ledger && (o.foreignKeys || o.ledgerForeignKeys)) {
    for (const fk of t.foreignKeys) {
      lines.push(`${T}${foreignKeySql(t, fk).split(' ADD  ')[1].replace(/\n/g, ' ')}`);
    }
  }
  if (t.ledger && o.checkConstraints) for (const ck of t.checks) lines.push(`${T}CONSTRAINT ${qn(ck.name)} CHECK ${wrapParens(ck.definition)}`);
  const lob = t.columns.some((c) => !c.computed && hasMax(c));
  let sql = `CREATE TABLE ${q2(t.schema, t.name)}(\n${lines.join(',\n')}\n) ON [PRIMARY]` + (lob ? ' TEXTIMAGE_ON [PRIMARY]' : '');
  if (t.ledger) sql += `\n${ledgerWith(t.ledger)}`;
  if (skipped.length) {
    sql = `/* Aviso: o casSQL não expõe a fórmula das colunas computadas (${skipped.map(qn).join(', ')}); elas foram omitidas deste script. */\n` + sql;
  }
  return sql;
}

export function defaultSql(t, c) {
  return `ALTER TABLE ${q2(t.schema, t.name)} ADD  CONSTRAINT ${qn(c.default.name)}  DEFAULT ${wrapParens(c.default.definition)} FOR ${qn(c.name)}`;
}

export function foreignKeySql(t, fk) {
  const cols = fk.columns.map((c) => qn(c.name)).join(', ');
  const refs = fk.columns.map((c) => qn(c.refName)).join(', ');
  let s = `ALTER TABLE ${q2(t.schema, t.name)}  WITH ${fk.notTrusted ? 'NOCHECK' : 'CHECK'} ADD  CONSTRAINT ${qn(fk.name)} FOREIGN KEY(${cols})\nREFERENCES ${q2(fk.refSchema, fk.refTable)} (${refs})`;
  if (fk.onUpdate) s += `\nON UPDATE ${FK_ACTION[fk.onUpdate]}`;
  if (fk.onDelete) s += `\nON DELETE ${FK_ACTION[fk.onDelete]}`;
  return s;
}

export const checkConstraintState = (t, name, enabled) => `ALTER TABLE ${q2(t.schema, t.name)} ${enabled ? 'CHECK' : 'NOCHECK'} CONSTRAINT ${qn(name)}`;

export function checkSql(t, ck) {
  return `ALTER TABLE ${q2(t.schema, t.name)}  WITH ${ck.notTrusted ? 'NOCHECK' : 'CHECK'} ADD  CONSTRAINT ${qn(ck.name)} CHECK  ${wrapParens(ck.definition)}`;
}

/** CREATE INDEX no formato do SSMS. */
export function indexSql(t, ix) {
  const uq = ix.unique ? 'UNIQUE ' : '';
  const cl = ix.clustered ? 'CLUSTERED' : 'NONCLUSTERED';
  let s = `CREATE ${uq}${cl} INDEX ${qn(ix.name)} ON ${q2(t.schema, t.name)}\n(\n${keyCols(ix.keys)}\n)`;
  if (ix.includes?.length) s += `\nINCLUDE(${ix.includes.map(qn).join(', ')})`;
  if (ix.filter) s += `\nWHERE ${wrapParens(ix.filter)}`;
  const ff = ix.fillFactor ? `, FILLFACTOR = ${ix.fillFactor}` : '';
  s += `\nWITH (${IDX_WITH.replace('ALLOW_PAGE_LOCKS = ON', 'ALLOW_PAGE_LOCKS = ON' + ff)}) ON [PRIMARY]`;
  return s;
}

export const statSql = (t, st) => `CREATE STATISTICS ${qn(st.name)} ON ${q2(t.schema, t.name)}(${st.columns.map(qn).join(', ')})` + (st.filter ? ` WHERE ${wrapParens(st.filter)}` : '');

export function extPropSql(schema, name, level1, prop, column = null) {
  let s = `EXEC sys.sp_addextendedproperty @name=${qs(prop.name)}, @value=${qs(prop.value)} , @level0type=N'SCHEMA',@level0name=${qs(schema)}, @level1type=N'${level1}',@level1name=${qs(name)}`;
  if (column) s += `, @level2type=N'COLUMN',@level2name=${qs(column)}`;
  return s;
}

export function permissionSql(schema, name, p) {
  const st = p.state; // GRANT | GRANT_WITH_GRANT_OPTION | DENY
  const verb = st === 'DENY' ? 'DENY' : 'GRANT';
  const col = p.column ? `(${qn(p.column)})` : '';
  return `${verb} ${p.permission}${col} ON ${q2(schema, name)} TO ${qn(p.grantee)}` + (st === 'GRANT_WITH_GRANT_OPTION' ? ' WITH GRANT OPTION' : '');
}

const existsGuard = (schema, name, types, body) =>
  `IF NOT EXISTS (SELECT * FROM sys.objects WHERE object_id = OBJECT_ID(N'${q2(schema, name).replace(/'/g, "''")}') AND type in (${types.map((x) => `N'${x}'`).join(', ')}))\nBEGIN\n${body}\nEND`;

/** Lotes do script CREATE de uma tabela segundo as opções. */
export function scriptTableCreate(t, db, o, level1 = 'TABLE') {
  const body = [];
  const create = createTableSql(t, o);
  body.push(o.checkExists ? existsGuard(t.schema, t.name, ['U'], create) : create);
  if (o.defaults && !t.ledger) for (const c of t.columns) if (c.default) body.push(defaultSql(t, c));
  if (o.foreignKeys && !t.ledger) {
    for (const fk of t.foreignKeys) {
      body.push(foreignKeySql(t, fk));
      body.push(checkConstraintState(t, fk.name, !fk.disabled));
    }
  }
  if (o.checkConstraints && !t.ledger) {
    for (const ck of t.checks) {
      body.push(checkSql(t, ck));
      body.push(checkConstraintState(t, ck.name, !ck.disabled));
    }
  }
  if (o.indexes) {
    for (const ix of t.indexes.filter((i) => !i.isPk && !i.isUq)) {
      body.push(indexSql(t, ix));
      if (ix.disabled) body.push(`ALTER INDEX ${qn(ix.name)} ON ${q2(t.schema, t.name)} DISABLE`);
    }
  }
  if (o.statistics) for (const st of t.stats || []) body.push(statSql(t, st));
  if (o.triggers) {
    for (const tr of t.triggers) {
      body.push(tr.definition);
      if (!t.ledger) body.push(`ALTER TABLE ${q2(t.schema, t.name)} ${tr.disabled ? 'DISABLE' : 'ENABLE'} TRIGGER ${qn(tr.name)}`);
      else if (tr.disabled) body.push(`DISABLE TRIGGER ${q2(t.schema, tr.name)} ON ${q2(t.schema, t.name)}`);
    }
  }
  if (o.extendedProps) for (const p of t.props) body.push(extPropSql(t.schema, t.name, level1, p, p.column));
  if (o.permissions) for (const p of t.perms || []) body.push(permissionSql(t.schema, t.name, p));
  return frame(o, db, 'Table', q2(t.schema, t.name), body, { ansiNulls: true, quotedId: true });
}

/** DROP TABLE (com IF EXISTS quando checkExists). */
export function scriptDrop(kw, schema, name, db, o, label = null) {
  const sql = `DROP ${kw} ${o.checkExists ? 'IF EXISTS ' : ''}${q2(schema, name)}`;
  return frame(o, db, label || kw[0] + kw.slice(1).toLowerCase(), q2(schema, name), [sql]);
}

export { joinBatches };

/** PK / UNIQUE como ALTER TABLE ... ADD CONSTRAINT (script de uma chave isolada). */
export function keySql(t, ix) {
  return `ALTER TABLE ${q2(t.schema, t.name)} ADD  CONSTRAINT ${qn(ix.name)} ${ix.isPk ? 'PRIMARY KEY' : 'UNIQUE'} ${ix.clustered ? 'CLUSTERED' : 'NONCLUSTERED'} \n(\n${keyCols(ix.keys)}\n)WITH (${KEY_WITH}) ON [PRIMARY]`;
}

/** Só as chaves estrangeiras (ADD + CHECK CONSTRAINT), para o assistente deixá-las no fim do script. */
export function fkBatches(t) {
  const out = [];
  for (const fk of t.foreignKeys) { out.push(foreignKeySql(t, fk)); out.push(checkConstraintState(t, fk.name, !fk.disabled)); }
  return out;
}
