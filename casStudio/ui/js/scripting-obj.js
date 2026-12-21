// Geradores puros: módulos (view/proc/função/gatilho), sequência, sinônimo, tipo, esquema, usuário, função,
// logon, banco, trabalho e DML (SELECT/INSERT/UPDATE/DELETE/EXEC). Recebem metadados prontos.
import { qn, q2, qs, replaceLeadingCreate, templateParam, isTrue } from './sql.js';
import { frame, frameDml, nl, trimEnd } from './scripting-gen.js';

const LABEL = { view: 'View', procedure: 'StoredProcedure', function: 'UserDefinedFunction', trigger: 'Trigger' };
const KW = { view: 'VIEW', procedure: 'PROCEDURE', function: 'FUNCTION', trigger: 'TRIGGER' };

/** Corpo de módulo conforme a ação. def = texto de OBJECT_DEFINITION. */
export function moduleText(def, action, o) {
  const text = nl(def);
  const by = action === 'ALTER' ? 'ALTER' : o.createOrAlter ? 'CREATE OR ALTER' : null;
  if (!by) return text;
  const r = replaceLeadingCreate(text, by);
  return r.replaced ? r.sql : text;
}

/** m = {schema, name, kind, definition, ansiNulls, quotedId, parentSchema?, parentName?, disabled?} */
export function scriptModule(m, db, action, o) {
  if (m.definition == null) {
    return frame(o, db, LABEL[m.kind] || 'Object', q2(m.schema, m.name),
      [`/* O texto de ${q2(m.schema, m.name)} não está disponível (objeto criptografado ou sem definição). */`]);
  }
  const body = [];
  if (o.checkExists && action !== 'ALTER' && !o.createOrAlter) {
    const types = { view: ['V'], procedure: ['P', 'PC'], function: ['FN', 'IF', 'TF', 'FS', 'FT'], trigger: ['TR', 'TA'] }[m.kind];
    const guard = `IF NOT EXISTS (SELECT * FROM sys.objects WHERE object_id = OBJECT_ID(N'${q2(m.schema, m.name).replace(/'/g, "''")}') AND type in (${types.map((x) => `N'${x}'`).join(', ')}))\nEXEC dbo.sp_executesql @statement = N'${moduleText(m.definition, 'CREATE', o).replace(/'/g, "''")}'`;
    body.push(guard);
  } else {
    body.push(moduleText(m.definition, action, o));
  }
  if (m.kind === 'trigger' && m.parentName && action !== 'ALTER') {
    body.push(`ALTER TABLE ${q2(m.parentSchema, m.parentName)} ${m.disabled ? 'DISABLE' : 'ENABLE'} TRIGGER ${qn(m.name)}`);
  }
  return frame(o, db, LABEL[m.kind], q2(m.schema, m.name), body, { ansiNulls: m.ansiNulls !== false, quotedId: m.quotedId !== false });
}

export function dropModule(kind, schema, name, db, o) {
  const sql = `DROP ${KW[kind]} ${o.checkExists ? 'IF EXISTS ' : ''}${q2(schema, name)}`;
  return frame(o, db, LABEL[kind], q2(schema, name), [sql]);
}

// ---- sequência / sinônimo / tipo ----
export function scriptSequence(s, db, o) {
  const num = (v) => String(v);
  const sql = `CREATE SEQUENCE ${q2(s.schema, s.name)} \n AS ${qn(s.type)}\n START WITH ${num(s.start)}\n INCREMENT BY ${num(s.increment)}\n MINVALUE ${num(s.min)}\n MAXVALUE ${num(s.max)}\n ${s.cycle ? 'CYCLE' : 'NO CYCLE'}` + (s.cached ? `\n CACHE ${s.cacheSize ?? ''}`.trimEnd() : '\n NO CACHE');
  return frame(o, db, 'Sequence', q2(s.schema, s.name), [sql]);
}

export function scriptSynonym(s, db, o) {
  const target = String(s.base || '').split('.').map((p) => (p.startsWith('[') ? p : qn(p))).join('.');
  return frame(o, db, 'Synonym', q2(s.schema, s.name), [`CREATE SYNONYM ${q2(s.schema, s.name)} FOR ${target}`]);
}

/** t = {schema, name, base:'nvarchar(60)', nullable} (alias) ou {tableType:true, columns:[{name,type,nullable}]}. */
export function scriptType(t, db, o) {
  let sql;
  if (t.tableType) {
    const cols = t.columns.map((c) => `\t${qn(c.name)} ${c.typeSql}${c.nullable ? ' NULL' : ' NOT NULL'}`).join(',\n');
    sql = `CREATE TYPE ${q2(t.schema, t.name)} AS TABLE(\n${cols}\n)`;
  } else {
    sql = `CREATE TYPE ${q2(t.schema, t.name)} FROM ${t.baseSql}${t.nullable ? ' NULL' : ' NOT NULL'}`;
  }
  return frame(o, db, 'UserDefinedType', q2(t.schema, t.name), [sql]);
}

// ---- segurança ----
export function scriptSchema(s, db, o) {
  const sql = `CREATE SCHEMA ${qn(s.name)}` + (s.owner && s.owner !== 'dbo' ? ` AUTHORIZATION ${qn(s.owner)}` : '');
  return frame(o, db, 'Schema', qn(s.name), [sql]);
}

export function scriptUser(u, db, o) {
  let sql = `CREATE USER ${qn(u.name)}` + (u.login ? ` FOR LOGIN ${qn(u.login)}` : ' WITHOUT LOGIN');
  if (u.defaultSchema) sql += ` WITH DEFAULT_SCHEMA=${qn(u.defaultSchema)}`;
  const body = [sql];
  for (const r of u.roles || []) body.push(`ALTER ROLE ${qn(r)} ADD MEMBER ${qn(u.name)}`);
  return frame(o, db, 'User', qn(u.name), body);
}

export function scriptRole(r, db, o) {
  const body = [`CREATE ROLE ${qn(r.name)}` + (r.owner && r.owner !== 'dbo' ? ` AUTHORIZATION ${qn(r.owner)}` : '')];
  for (const m of r.members || []) body.push(`ALTER ROLE ${qn(r.name)} ADD MEMBER ${qn(m)}`);
  return frame(o, db, 'Role', qn(r.name), body);
}

/** A senha nunca é exportada. */
export function scriptLogin(l, db, o) {
  const defaults = `DEFAULT_DATABASE=${qn(l.defaultDb || 'master')}, DEFAULT_LANGUAGE=${qn(l.defaultLanguage || 'us_english')}`;
  const body = [l.windows
    ? `CREATE LOGIN ${qn(l.name)} FROM WINDOWS WITH ${defaults}`
    : `/* Por segurança, a senha foi substituída */\nCREATE LOGIN ${qn(l.name)} WITH PASSWORD=${templateParam('senha', 'nvarchar', '')}, ${defaults}, CHECK_EXPIRATION=${l.checkExpiration ? 'ON' : 'OFF'}, CHECK_POLICY=${l.checkPolicy ? 'ON' : 'OFF'}`];
  if (l.disabled) body.push(`ALTER LOGIN ${qn(l.name)} DISABLE`);
  for (const r of l.roles || []) body.push(`ALTER SERVER ROLE ${qn(r)} ADD MEMBER ${qn(l.name)}`);
  return frame({ ...o, includeUse: false }, null, 'Login', qn(l.name), body);
}

/** d = {name, collation, compat, recovery, readOnly, userAccess, files:[{name, physical, type:'ROWS'|'LOG', sizeKb, maxKb, growthKb, percent}]} */
export function scriptDatabase(d, db, o) {
  const data = d.files.filter((f) => f.type === 'ROWS');
  const log = d.files.filter((f) => f.type === 'LOG');
  const fileSql = (f) => {
    const size = Math.max(Number(f.sizeKb) || 0, 8192);
    const max = f.maxKb == null || Number(f.maxKb) < 0 ? 'UNLIMITED' : `${Number(f.maxKb)}KB`;
    const grow = f.percent ? `${f.growth}%` : `${Number(f.growthKb) || 65536}KB`;
    return `( NAME = ${qs(f.name)}, FILENAME = ${qs(f.physical)} , SIZE = ${size}KB , MAXSIZE = ${max}, FILEGROWTH = ${grow} )`;
  };
  let create = `CREATE DATABASE ${qn(d.name)}`;
  if (data.length) create += `\n ON PRIMARY \n${data.map(fileSql).join(',\n')}`;
  if (log.length) create += `\n LOG ON \n${log.map(fileSql).join(',\n')}`;
  if (d.collation) create += `\n COLLATE ${d.collation}`;
  const body = [create];
  if (d.compat) body.push(`ALTER DATABASE ${qn(d.name)} SET COMPATIBILITY_LEVEL = ${d.compat}`);
  if (d.recovery) body.push(`ALTER DATABASE ${qn(d.name)} SET RECOVERY ${d.recovery} `);
  body.push(`ALTER DATABASE ${qn(d.name)} SET ${d.readOnly ? 'READ_ONLY' : 'READ_WRITE'} `);
  body.push(`ALTER DATABASE ${qn(d.name)} SET ${d.userAccess === 'SINGLE_USER' ? 'SINGLE_USER' : d.userAccess === 'RESTRICTED_USER' ? 'RESTRICTED_USER' : 'MULTI_USER'} `);
  return frame({ ...o, includeUse: false }, null, 'Database', qn(d.name), body);
}

export function dropDatabase(name, o) {
  return frame({ ...o, includeUse: false }, null, 'Database', qn(name), [`DROP DATABASE ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`]);
}

/** j = {name, enabled, description, category, owner, steps:[...], schedules:[...]} (colunas de msdb). */
export function scriptJob(j, o) {
  const body = [];
  const v = [`DECLARE @jobId BINARY(16)`];
  v.push(`EXEC msdb.dbo.sp_add_job @job_name=${qs(j.name)}, @enabled=${isTrue(j.enabled) ? 1 : 0}, @description=${qs(j.description || 'Nenhuma descrição disponível.')}, @category_name=${qs(j.category || '[Uncategorized (Local)]')}, @job_id = @jobId OUTPUT`);
  for (const s of j.steps) {
    v.push(`EXEC msdb.dbo.sp_add_jobstep @job_id=@jobId, @step_name=${qs(s.name)}, @step_id=${s.id}, @subsystem=${qs(s.subsystem)}, @command=${qs(s.command)}, @database_name=${qs(s.database || 'master')}, @on_success_action=${s.onSuccess}, @on_fail_action=${s.onFail}, @retry_attempts=${s.retries || 0}, @retry_interval=${s.retryInterval || 0}`);
  }
  v.push(`EXEC msdb.dbo.sp_update_job @job_id = @jobId, @start_step_id = ${j.startStep || 1}`);
  for (const sc of j.schedules) {
    v.push(`EXEC msdb.dbo.sp_add_schedule @schedule_name=${qs(sc.name)}, @enabled=${isTrue(sc.enabled) ? 1 : 0}, @freq_type=${sc.freqType}, @freq_interval=${sc.freqInterval}, @freq_subday_type=${sc.subdayType}, @freq_subday_interval=${sc.subdayInterval}, @active_start_date=${sc.startDate}, @active_end_date=${sc.endDate}, @active_start_time=${sc.startTime}, @active_end_time=${sc.endTime}`);
    v.push(`EXEC msdb.dbo.sp_attach_schedule @job_id=@jobId, @schedule_name=${qs(sc.name)}`);
  }
  v.push(`EXEC msdb.dbo.sp_add_jobserver @job_id = @jobId, @server_name = N'(local)'`);
  body.push(v.join('\n'));
  return frame({ ...o, includeUse: true }, 'msdb', 'Job', qn(j.name), body);
}

export function dropJob(name, o) {
  const sql = `EXEC msdb.dbo.sp_delete_job @job_name=${qs(name)}, @delete_unused_schedule=1`;
  return frame({ ...o, includeUse: true }, 'msdb', 'Job', qn(name), [sql]);
}

// ---- índice / chave / restrição / estatística (sobre meta de tabela) ----
export const dropIndexSql = (t, name, o) => `DROP INDEX ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)} ON ${q2(t.schema, t.name)}`;
export const dropConstraintSql = (t, name, o) => `ALTER TABLE ${q2(t.schema, t.name)} DROP CONSTRAINT ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`;
export const dropStatSql = (t, name) => `DROP STATISTICS ${q2(t.schema, t.name)}.${qn(name)}`;

// ---- DML ----
/** SELECT no formato do SSMS: SELECT [c1]\n      ,[c2]\n  FROM [db].[dbo].[T] */
export function selectSql(db, schema, name, cols) {
  const list = cols.map((c, i) => (i ? '      ,' : '') + qn(c.name)).join('\n');
  return `SELECT ${list}\n  FROM ${qn(db)}.${q2(schema, name)}`;
}

/** SELECT TOP (N) do "Selecionar as N linhas superiores". */
export function selectTopSql(db, schema, name, cols, top) {
  const list = cols.map((c, i) => (i ? '      ,' : '') + qn(c.name)).join('\n');
  return `/****** Script do comando SelectTopNRows do SSMS  ******/\nSELECT TOP (${top}) ${list}\n  FROM ${qn(db)}.${q2(schema, name)}`;
}

const writable = (cols) => cols.filter((c) => !c.computed && !c.identity && !/^(timestamp|rowversion)$/i.test(c.type));
const ph = (c) => templateParam(c.name, c.type.replace(/\(.*$/, '').toLowerCase() === c.type.toLowerCase() ? c.type : c.type, '');

/** INSERT ... VALUES (<Id, int,>, ...) */
export function insertSql(db, schema, name, cols) {
  const cs = writable(cols);
  const names = cs.map((c, i) => (i ? '           ,' : '') + qn(c.name)).join('\n');
  const vals = cs.map((c, i) => (i ? '           ,' : '') + ph(c)).join('\n');
  return `INSERT INTO ${qn(db)}.${q2(schema, name)}\n           (${names})\n     VALUES\n           (${vals})`;
}

export function updateSql(db, schema, name, cols) {
  const cs = writable(cols);
  const sets = cs.map((c, i) => (i ? '      ,' : '') + `${qn(c.name)} = ${ph(c)}`).join('\n');
  return `UPDATE ${qn(db)}.${q2(schema, name)}\n   SET ${sets}\n WHERE ${templateParam('Condições de Pesquisa', '', '')}`;
}

export const deleteSql = (db, schema, name) => `DELETE FROM ${qn(db)}.${q2(schema, name)}\n      WHERE ${templateParam('Condições de Pesquisa', '', '')}`;

/** EXECUTE de procedimento / SELECT de função. params = [{name:'@p', type, output}] */
export function executeSql(db, schema, name, params, isFunction = false) {
  if (isFunction) {
    return `SELECT ${q2(schema, name)}(${params.map((p) => templateParam(p.name, p.type, '')).join(', ')})`;
  }
  const args = params.map((p) => `${p.name} = ${templateParam(p.name, p.type, '')}${p.output ? ' OUTPUT' : ''}`).join(',\n\t\t');
  return `DECLARE\t@return_value int\n\nEXEC\t@return_value = ${q2(schema, name)}` + (params.length ? `\n\t\t${args}` : '') + `\n\nSELECT\t'Return Value' = @return_value\n`;
}
export function dmlFrame(o, db, sql) { return frameDml(o, db, [sql]); }
export { trimEnd };
