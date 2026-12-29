// Geração em lote (assistente Gerar Scripts): ordem por dependência, FKs ao final, INSERTs de dados.
import { studio } from './studio.js';
import { qn, q2 } from './sql.js';
import { withDefaults, joinBatches, orderByDependency, frame } from './scripting-gen.js';
import { scriptBatches } from './scripting-core.js';
import { foreignKeySql, checkConstraintState } from './scripting-table.js';
import { dataBatches } from './scripting-data.js';
import * as M from './scripting-meta.js';

export const KIND_ORDER = ['schema', 'role', 'user', 'type', 'sequence', 'table', 'function', 'view', 'procedure', 'synonym', 'trigger'];
export const KIND_TITLE = {
  schema: 'Esquema', role: 'Função de Banco de Dados', user: 'Usuário', type: 'Tipo', sequence: 'Sequência', table: 'Tabela', function: 'Função',
  view: 'Exibição', procedure: 'Procedimento Armazenado', synonym: 'Sinônimo', trigger: 'Gatilho de Banco de Dados',
};
export const keyOf = (o) => (o.schema ? `${o.schema}.${o.name}` : o.name);

/** Ordena a seleção: por tipo (KIND_ORDER) e, nas tabelas, por dependência de FK. edges = [{from,to}] (de fkEdges). */
export function orderObjects(objs, edges = []) {
  const out = [];
  for (const kind of KIND_ORDER) {
    const list = objs.filter((o) => o.kind === kind);
    if (kind === 'table') {
      const by = new Map(list.map((o) => [keyOf(o), o]));
      for (const k of orderByDependency([...by.keys()], edges)) out.push(by.get(k));
    } else out.push(...[...list].sort((a, b) => keyOf(a).localeCompare(keyOf(b))));
  }
  return out;
}

/** Lê as linhas de uma tabela e devolve os lotes de INSERT. */
export async function tableDataBatches(server, db, t, size, maxRows = 1000000) {
  const cols = await M.loadColumns(server, db, t.schema, t.name);
  const use = cols.filter((c) => !c.computed && !/^(timestamp|rowversion)$/i.test(c.type));
  if (!use.length) return { batches: [], rows: 0, truncated: false };
  const r = await studio.exec(server, `SELECT ${use.map((c) => qn(c.name)).join(', ')} FROM ${q2(t.schema, t.name)}`, { db, maxRows });
  const rows = r.results?.[0]?.rows || [];
  return { batches: dataBatches(t.schema, t.name, use, rows, size), rows: rows.length, truncated: !!r.results?.[0]?.truncated };
}

/** Gera os scripts da seleção. Devolve [{label, kind, name, batches, error, rows?, truncated?}], na ordem final.
 *  o.scriptType: schema | data | both. o.deferForeignKeys: FKs no fim (padrão: true quando há mais de uma tabela). */
export async function generateAll(server, db, objs, opts = {}, progress = () => {}) {
  const o = { ...withDefaults(opts), includeUse: false };
  const wantSchema = o.scriptType !== 'data';
  const wantData = o.scriptType !== 'schema';
  const edges = objs.some((x) => x.kind === 'table') ? await M.fkEdges(server, db) : [];
  const ordered = orderObjects(objs, edges);
  const defer = o.deferForeignKeys ?? ordered.filter((x) => x.kind === 'table').length > 1;
  const out = [];
  const tables = [];
  const emit = (entry) => { out.push(entry); progress(entry); };
  if (wantSchema) {
    for (const ob of ordered) {
      const entry = { label: `${KIND_TITLE[ob.kind] || ob.kind} ${keyOf(ob)}`, kind: ob.kind, name: keyOf(ob), batches: [], error: null };
      try {
        const so = ob.kind === 'table' && defer ? { ...o, foreignKeys: false, ledgerForeignKeys: o.foreignKeys } : o;
        entry.batches = await scriptBatches(server, db, { schema: ob.schema, name: ob.name, kind: ob.kind, database: ob.database }, 'CREATE', so);
        if (ob.kind === 'table') tables.push(ob);
      } catch (e) { entry.error = e.message || String(e); }
      emit(entry);
    }
    if (defer && o.foreignKeys && tables.length) {
      for (const t of tables) {
        const entry = { label: `Chaves estrangeiras de ${keyOf(t)}`, kind: 'foreign-keys', name: keyOf(t), batches: [], error: null };
        try {
          const meta = await M.loadTable(server, db, t.schema, t.name);
          for (const fk of meta.ledger ? [] : meta.foreignKeys) { // Ledger: já estão no CREATE TABLE
            entry.batches.push(...frame({ ...o, includeUse: false }, db, 'ForeignKey', `${q2(t.schema, t.name)}.${qn(fk.name)}`, [foreignKeySql(meta, fk), checkConstraintState(meta, fk.name, !fk.disabled)]));
          }
        } catch (e) { entry.error = e.message || String(e); }
        if (entry.batches.length || entry.error) emit(entry);
      }
    }
  }
  if (wantData) {
    for (const t of ordered.filter((x) => x.kind === 'table')) {
      const entry = { label: `Dados de ${keyOf(t)}`, kind: 'data', name: keyOf(t), batches: [], error: null };
      try {
        const d = await tableDataBatches(server, db, t, Math.max(1, Number(o.dataBatchSize) || 100));
        entry.batches = d.batches; entry.rows = d.rows; entry.truncated = d.truncated;
        if (d.batches.length) entry.batches[0] = `/****** Dados de ${q2(t.schema, t.name)}: ${d.rows} linha(s) ******/\n` + entry.batches[0];
      } catch (e) { entry.error = e.message || String(e); }
      emit(entry);
    }
  }
  return out;
}

/** Junta as entradas num único texto: USE uma vez no início (opção), lotes separados por GO. */
export function combine(entries, db, o) {
  const opt = withDefaults(o);
  const all = [];
  if (opt.includeUse && db) all.push('USE ' + qn(db));
  for (const e of entries) for (const b of e.batches) all.push(b);
  return joinBatches(all);
}

/** Nome de arquivo seguro para um objeto. */
export const fileNameOf = (e) => e.label.replace(/[\\/:*?"<>|]+/g, '_').replace(/\s+/g, '_') + '.sql';

/** Texto de uma entrada isolada (modo "um arquivo por objeto"), com USE. */
export function entryText(e, db, o) {
  const opt = withDefaults(o);
  return joinBatches([...(opt.includeUse && db ? ['USE ' + qn(db)] : []), ...e.batches]);
}