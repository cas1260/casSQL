// Núcleo do Gerar Script como sem DOM (usado por scripting.js, pelo assistente e pelos testes ao vivo).
import { studio } from './studio.js';
import { qn, q2 } from './sql.js';
import { withDefaults, joinBatches, normKind, frame } from './scripting-gen.js';
import * as TB from './scripting-table.js';
import * as OB from './scripting-obj.js';
import * as M from './scripting-meta.js';
import { isBrokerKind, scriptBroker } from './scripting-broker.js';
import { scriptAssembly } from './scripting-assembly.js';
export const ACTIONS = ['CREATE', 'ALTER', 'DROP', 'DROP_CREATE', 'SELECT', 'INSERT', 'UPDATE', 'DELETE', 'EXECUTE'];
const noAction = (kind, action) => new Error(`A ação ${action} não está disponível para este tipo de objeto (${kind}).`);

export const scriptOptions = () => withDefaults(studio.settings?.scripting);

/** Lotes (sem "GO") do script do objeto. opts sobrepõe as opções salvas. */
export async function scriptBatches(server, db, obj, action, opts = {}) {
  const o = { ...scriptOptions(), ...opts };
  const kind = normKind(obj);
  const { schema, name } = obj;
  action = String(action || 'CREATE').toUpperCase();
  if (action === 'DROP_CREATE') {
    const d = await scriptBatches(server, db, obj, 'DROP', o);
    const c = await scriptBatches(server, db, obj, 'CREATE', { ...o, includeUse: false });
    return [...d, ...c];
  }
  const dml = async () => {
    if (!['table', 'view', 'function'].includes(kind) && !['EXECUTE'].includes(action)) throw noAction(kind, action);
    if (action === 'EXECUTE') {
      if (kind !== 'procedure' && kind !== 'function') throw noAction(kind, action);
      const ps = await M.loadParams(server, db, schema, name);
      return OB.dmlFrame(o, db, OB.executeSql(db, schema, name, ps, kind === 'function'));
    }
    const cols = await M.loadColumns(server, db, schema, name);
    if (!cols.length) throw new Error(`${q2(schema, name)} não tem colunas.`);
    const sql = { SELECT: OB.selectSql, INSERT: OB.insertSql, UPDATE: OB.updateSql, DELETE: OB.deleteSql }[action](db, schema, name, cols);
    return OB.dmlFrame(o, db, sql);
  };
  if (['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'EXECUTE'].includes(action)) {
    if (action === 'EXECUTE' && kind === 'procedure') return dml();
    if (kind === 'procedure') throw noAction(kind, action);
    if (kind === 'function' && action !== 'SELECT' && action !== 'EXECUTE') throw noAction(kind, action);
    if (kind === 'function' && action === 'SELECT') {
      const ps = await M.loadParams(server, db, schema, name);
      const cols = await M.loadColumns(server, db, schema, name);
      if (cols.length) return OB.dmlFrame(o, db, OB.selectSql(db, schema, name, cols).replace(/FROM (.*)$/, (_, t) => `FROM ${t.replace(/^\[[^\]]+\]\./, '')}(${ps.map((p) => `<${p.name}, ${p.type},>`).join(', ')})`));
      return OB.dmlFrame(o, db, OB.executeSql(db, schema, name, ps, true));
    }
    return dml();
  }
  if (action !== 'CREATE' && action !== 'ALTER' && action !== 'DROP') throw noAction(kind, action);
  const parent = obj.parent;
  if (isBrokerKind(kind)) {
    if (action === 'ALTER') throw noAction(kind, action);
    return scriptBroker(server, db, kind, schema, name, action, o);
  }
  if (kind === 'assembly') {
    if (action === 'ALTER') throw noAction(kind, action);
    return scriptAssembly(server, db, name, action, o);
  }
  switch (kind) {
    case 'table': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return TB.scriptDrop('TABLE', schema, name, db, o);
      return TB.scriptTableCreate(await M.loadTable(server, db, schema, name), db, o);
    }
    case 'view': case 'procedure': case 'function': {
      if (action === 'DROP') return OB.dropModule(kind, schema, name, db, o);
      return OB.scriptModule(await M.loadModule(server, db, schema, name, kind), db, action, o);
    }
    case 'trigger': {
      if (obj.database || (!schema && !parent)) {
        if (action === 'DROP') return frame(o, db, 'Trigger', qn(name), [`DROP TRIGGER ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)} ON DATABASE`]);
        return OB.scriptModule(await M.loadDbTrigger(server, db, name), db, action, o);
      }
      if (action === 'DROP') return OB.dropModule('trigger', schema, name, db, o);
      return OB.scriptModule(await M.loadModule(server, db, schema, name, 'trigger'), db, action, o);
    }
    case 'sequence': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return TB.scriptDrop('SEQUENCE', schema, name, db, o, 'Sequence');
      return OB.scriptSequence(await M.loadSequence(server, db, schema, name), db, o);
    }
    case 'synonym': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return TB.scriptDrop('SYNONYM', schema, name, db, o, 'Synonym');
      return OB.scriptSynonym(await M.loadSynonym(server, db, schema, name), db, o);
    }
    case 'type': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return TB.scriptDrop('TYPE', schema, name, db, o, 'UserDefinedType');
      return OB.scriptType(await M.loadType(server, db, schema, name), db, o);
    }
    case 'schema': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return frame(o, db, 'Schema', qn(name), [`DROP SCHEMA ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`]);
      return OB.scriptSchema(await M.loadSchema(server, db, name), db, o);
    }
    case 'user': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return frame(o, db, 'User', qn(name), [`DROP USER ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`]);
      return OB.scriptUser(await M.loadUser(server, db, name), db, o);
    }
    case 'role': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return frame(o, db, 'Role', qn(name), [`DROP ROLE ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`]);
      return OB.scriptRole(await M.loadRole(server, db, name), db, o);
    }
    case 'login': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return frame({ ...o, includeUse: false }, null, 'Login', qn(name), [`DROP LOGIN ${qn(name)}`]);
      return OB.scriptLogin(await M.loadLogin(server, name), db, o);
    }
    case 'database': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return OB.dropDatabase(name, o);
      return OB.scriptDatabase(await M.loadDatabase(server, name), db, o);
    }
    case 'job': {
      if (action === 'ALTER') throw noAction(kind, action);
      if (action === 'DROP') return OB.dropJob(name, o);
      return OB.scriptJob(await M.loadJob(server, name), o);
    }
    case 'index': case 'key': case 'constraint': case 'statistic': case 'default':
      return scriptChild(server, db, obj, kind, action, o);
    default:
      throw new Error(`Não há geração de script para este tipo de objeto (${obj.type || obj.kind}).`);
  }
}

/** Índice / chave / restrição / estatística: o pai (tabela) vem em obj.parent. */
async function scriptChild(server, db, obj, kind, action, o) {
  if (action === 'ALTER') throw noAction(kind, action);
  const p = obj.parent || { schema: obj.schema, name: obj.parentName };
  if (!p?.name) throw new Error('Não foi possível identificar a tabela deste objeto.');
  const t = await M.loadTable(server, db, p.schema || obj.schema, p.name);
  const label = { index: 'Index', key: 'Key', constraint: 'Constraint', statistic: 'Statistic', default: 'Default' }[kind];
  const full = `${q2(t.schema, t.name)}.${qn(obj.name)}`;
  const ix = t.indexes.find((i) => i.name === obj.name);
  const fk = t.foreignKeys.find((f) => f.name === obj.name);
  const ck = t.checks.find((c) => c.name === obj.name);
  const df = t.columns.find((c) => c.default?.name === obj.name);
  const st = t.stats.find((s) => s.name === obj.name);
  const mk = (sql) => frame(o, db, label, full, [sql]);
  if (action === 'DROP') {
    if (st) return mk(OB.dropStatSql(t, obj.name));
    if (ix && !ix.isPk && !ix.isUq) return mk(OB.dropIndexSql(t, obj.name, o));
    return mk(OB.dropConstraintSql(t, obj.name, o));
  }
  if (ix && (ix.isPk || ix.isUq)) return mk(TB.keySql(t, ix));
  if (ix) return mk(TB.indexSql(t, ix));
  if (fk) return frame(o, db, label, full, [TB.foreignKeySql(t, fk), TB.checkConstraintState(t, fk.name, !fk.disabled)]);
  if (ck) return frame(o, db, label, full, [TB.checkSql(t, ck), TB.checkConstraintState(t, ck.name, !ck.disabled)]);
  if (df) return mk(TB.defaultSql(t, df));
  if (st) return mk(TB.statSql(t, st));
  throw new Error(`"${obj.name}" não foi encontrado na tabela ${q2(t.schema, t.name)}.`);
}

/** Texto completo (lotes separados por GO). */
export async function getScript(server, db, obj, action, opts = {}) {
  return joinBatches(await scriptBatches(server, db, obj, action, opts));
}
