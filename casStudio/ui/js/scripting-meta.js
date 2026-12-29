// Leitura do catálogo do casSQL para os geradores de script. Só consulta; nenhuma regra de T-SQL aqui.
// Cada loadX devolve o objeto de metadados que os geradores puros (scripting-table.js / scripting-obj.js) esperam.
import { studio } from './studio.js';
import { qs, q2, qn, typeDisplay, sqlLiteral, isTrue, parseTypeSpec } from './sql.js';

const q = (server, sql, db) => studio.query(server, sql, { db });
const qa = (server, sql, db) => studio.queryAll(server, sql, { db });
const oid = (schema, name) => `OBJECT_ID(${qs(q2(schema, name))})`;
const num = (v) => (v == null || v === '' ? null : Number(v));
const str = (v) => (v == null ? null : String(v));

export async function dbCollation(server, db) {
  const r = await q(server, 'SELECT collation_name FROM sys.databases WHERE name = DB_NAME()', db);
  return r[0]?.collation_name || null;
}

function colType(r) {
  return typeDisplay(r.type_name, r.max_length, r.precision, r.scale);
}

export async function loadTable(server, db, schema, name) {
  const O = oid(schema, name);
  const [cols, fkRows, idxRows, idxCols, trig, props, perms, stats, statCols] = await qa(server, `
SELECT c.column_id, c.name, t.name AS type_name, t.is_user_defined, SCHEMA_NAME(t.schema_id) AS type_schema, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.is_computed, c.collation_name, CAST(ic.seed_value AS bigint) AS seed_value, CAST(ic.increment_value AS bigint) AS increment_value, cc.definition AS computed_definition, cc.is_persisted AS computed_persisted, dc.name AS default_name, dc.definition AS default_definition FROM sys.columns c JOIN sys.types t ON t.user_type_id = c.user_type_id LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id WHERE c.object_id = ${O} ORDER BY c.column_id;
SELECT fk.name, fk.delete_referential_action, fk.update_referential_action, fk.is_disabled, fk.is_not_trusted, SCHEMA_NAME(ro.schema_id) AS ref_schema, ro.name AS ref_table, fkc.constraint_column_id, pc.name AS column_name, rc.name AS ref_column FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id JOIN sys.objects ro ON ro.object_id = fk.referenced_object_id WHERE fk.parent_object_id = ${O} ORDER BY fk.name, fkc.constraint_column_id;
SELECT i.index_id, i.name, i.type_desc, i.is_unique, i.is_primary_key, i.is_unique_constraint, i.is_disabled, i.filter_definition, i.fill_factor FROM sys.indexes i WHERE i.object_id = ${O} AND i.index_id > 0 ORDER BY i.index_id;
SELECT ic.index_id, ic.key_ordinal, ic.is_descending_key, ic.is_included_column, c.name FROM sys.index_columns ic JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE ic.object_id = ${O} ORDER BY ic.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id;
SELECT t.name, m.definition, t.is_disabled FROM sys.triggers t JOIN sys.sql_modules m ON m.object_id = t.object_id WHERE t.parent_id = ${O} ORDER BY t.name;
SELECT c.name AS column_name, ep.name, CAST(ep.value AS nvarchar(max)) AS value FROM sys.extended_properties ep LEFT JOIN sys.columns c ON c.object_id = ep.major_id AND c.column_id = ep.minor_id AND ep.minor_id > 0 WHERE ep.class = 1 AND ep.major_id = ${O} ORDER BY ep.minor_id, ep.name;
SELECT pr.name AS grantee, p.permission_name, p.state_desc, c.name AS column_name FROM sys.database_permissions p JOIN sys.database_principals pr ON pr.principal_id = p.grantee_principal_id LEFT JOIN sys.columns c ON c.object_id = p.major_id AND c.column_id = p.minor_id AND p.minor_id > 0 WHERE p.class = 1 AND p.major_id = ${O} ORDER BY pr.name, p.permission_name;
SELECT s.stats_id, s.name, s.filter_definition FROM sys.stats s WHERE s.object_id = ${O} AND s.user_created = 1 ORDER BY s.stats_id;
SELECT sc.stats_id, sc.stats_column_id, c.name FROM sys.stats_columns sc JOIN sys.columns c ON c.object_id = sc.object_id AND c.column_id = sc.column_id WHERE sc.object_id = ${O} ORDER BY sc.stats_id, sc.stats_column_id`, db);
  if (!cols.length) throw new Error(`A tabela ${q2(schema, name)} não existe ou não tem colunas.`);

  const t = { schema, name, dbCollation: await dbCollation(server, db), columns: [], indexes: [], foreignKeys: [], checks: [], triggers: [], stats: [], props: [], perms: [] };
  for (const c of cols) {
    const udt = isTrue(c.is_user_defined);
    t.columns.push({
      name: c.name, type: udt ? c.type_name : colType(c), udt, typeSchema: udt ? c.type_schema : null,
      nullable: isTrue(c.is_nullable), collation: str(c.collation_name),
      identity: isTrue(c.is_identity) ? { seed: c.seed_value ?? 1, inc: c.increment_value ?? 1 } : null,
      computed: isTrue(c.is_computed) ? { definition: str(c.computed_definition), persisted: isTrue(c.computed_persisted) } : null,
      default: c.default_name ? { name: c.default_name, definition: String(c.default_definition ?? '') } : null,
    });
  }
  const byIdx = new Map();
  for (const r of idxCols) {
    if (!byIdx.has(r.index_id)) byIdx.set(r.index_id, { keys: [], includes: [] });
    const e = byIdx.get(r.index_id);
    if (isTrue(r.is_included_column)) e.includes.push(r.name); else e.keys.push({ name: r.name, desc: isTrue(r.is_descending_key) });
  }
  for (const i of idxRows) {
    const e = byIdx.get(i.index_id) || { keys: [], includes: [] };
    t.indexes.push({
      name: i.name, clustered: /^CLUSTERED/i.test(i.type_desc), unique: isTrue(i.is_unique), isPk: isTrue(i.is_primary_key),
      isUq: isTrue(i.is_unique_constraint), disabled: isTrue(i.is_disabled), filter: str(i.filter_definition),
      fillFactor: num(i.fill_factor) || 0, keys: e.keys, includes: e.includes,
    });
  }
  const fks = new Map();
  for (const r of fkRows) {
    if (!fks.has(r.name)) {
      fks.set(r.name, { name: r.name, refSchema: r.ref_schema, refTable: r.ref_table, onDelete: num(r.delete_referential_action) || 0, onUpdate: num(r.update_referential_action) || 0, disabled: isTrue(r.is_disabled), notTrusted: isTrue(r.is_not_trusted), columns: [] });
    }
    fks.get(r.name).columns.push({ name: r.column_name, refName: r.ref_column });
  }
  t.foreignKeys = [...fks.values()];
  const ckRows = await q(server, `SELECT name, definition, is_disabled, is_not_trusted FROM sys.check_constraints WHERE parent_object_id = ${O} ORDER BY name`, db);
  t.checks = ckRows.map((r) => ({ name: r.name, definition: String(r.definition ?? ''), disabled: isTrue(r.is_disabled), notTrusted: isTrue(r.is_not_trusted) }));
  t.triggers = trig.map((r) => ({ name: r.name, definition: String(r.definition ?? ''), disabled: isTrue(r.is_disabled) }));
  t.props = props.map((r) => ({ column: str(r.column_name), name: r.name, value: str(r.value) }));
  t.perms = perms.map((r) => ({ grantee: r.grantee, permission: r.permission_name, state: r.state_desc, column: str(r.column_name) }));
  const sc = new Map();
  for (const r of statCols) { if (!sc.has(r.stats_id)) sc.set(r.stats_id, []); sc.get(r.stats_id).push(r.name); }
  t.stats = stats.map((s) => ({ name: s.name, columns: sc.get(s.stats_id) || [], filter: str(s.filter_definition) }));
  await loadLedger(server, db, O, t);
  return t;
}

/** Acrescenta t.ledger e, nas colunas, generated/hidden. Tabela comum fica como estava. */
async function loadLedger(server, db, O, t) {
  // * porque as colunas de Ledger podem não existir na visão do servidor.
  const [tab] = await q(server, `SELECT * FROM sys.tables WHERE object_id = ${O}`, db);
  const type = num(tab?.ledger_type) || 0;
  if (!type) return;
  const named = async (view, id) => {
    if (num(id) == null) return null;
    const [r] = await q(server, `SELECT SCHEMA_NAME(schema_id) AS s, name FROM sys.${view} WHERE object_id = ${num(id)}`, db);
    return r ? { schema: r.s, name: r.name } : null;
  };
  t.ledger = { type, history: await named('tables', tab.history_table_id), view: await named('views', tab.ledger_view_id) };
  const rows = await q(server, `SELECT name, generated_always_type, is_hidden, is_dropped_ledger_column FROM sys.columns WHERE object_id = ${O}`, db);
  for (const r of rows) {
    const c = t.columns.find((x) => x.name === r.name);
    if (c) Object.assign(c, { generated: num(r.generated_always_type) || 0, hidden: isTrue(r.is_hidden), dropped: isTrue(r.is_dropped_ledger_column) });
  }
}

/** Colunas simples (nome, tipo, computada, identidade) para SELECT/INSERT/UPDATE; vale para tabela, exibição e função de tabela. */
export async function loadColumns(server, db, schema, name) {
  const rows = await q(server, `SELECT c.name, t.name AS type_name, t.is_user_defined, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.is_computed FROM sys.columns c JOIN sys.types t ON t.user_type_id = c.user_type_id WHERE c.object_id = ${oid(schema, name)} ORDER BY c.column_id`, db);
  return rows.map((c) => ({
    name: c.name, type: isTrue(c.is_user_defined) ? c.type_name : colType(c), nullable: isTrue(c.is_nullable),
    identity: isTrue(c.is_identity), computed: isTrue(c.is_computed),
  }));
}

export async function loadModule(server, db, schema, name, kind) {
  const r = await q(server, `SELECT m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier, o.type FROM sys.sql_modules m JOIN sys.objects o ON o.object_id = m.object_id WHERE m.object_id = ${oid(schema, name)}`, db);
  if (!r.length) return loadClrModule(server, db, schema, name, kind);
  const m = { schema, name, kind, definition: r[0].definition == null ? null : String(r[0].definition), ansiNulls: isTrue(r[0].uses_ansi_nulls), quotedId: isTrue(r[0].uses_quoted_identifier) };
  if (kind === 'trigger') {
    const t = await q(server, `SELECT t.is_disabled, SCHEMA_NAME(o.schema_id) AS ps, o.name AS pn FROM sys.triggers t LEFT JOIN sys.objects o ON o.object_id = t.parent_id WHERE t.object_id = ${oid(schema, name)}`, db);
    if (t[0]) { m.disabled = isTrue(t[0].is_disabled); m.parentSchema = str(t[0].ps); m.parentName = str(t[0].pn); }
  }
  return m;
}

/** Rotina CLR não tem linha em sys.sql_modules: a definição é montada a partir do catálogo de assemblies. */
async function loadClrModule(server, db, schema, name, kind) {
  const O = oid(schema, name);
  const full = q2(schema, name);
  const o = await q(server, `SELECT type FROM sys.objects WHERE object_id = ${O}`, db);
  const type = String(o[0]?.type || '').trim();
  if (type === 'TA') throw new Error(`Não há geração de script para o gatilho CLR ${full}.`);
  if (type === 'AF') throw new Error(`Não há geração de script para o agregado CLR ${full}.`);
  if (!['PC', 'FS', 'FT'].includes(type)) throw new Error(`O objeto ${full} não existe ou não tem definição.`);

  // m.* porque null_on_null_input pode não existir na visão do servidor.
  const [mods, params, cols] = await qa(server, `SELECT m.*, a.name AS assembly_name, USER_NAME(m.execute_as_principal_id) AS execute_as_name FROM sys.assembly_modules m JOIN sys.assemblies a ON a.assembly_id = m.assembly_id WHERE m.object_id = ${O};
SELECT p.parameter_id, p.name, t.name AS type_name, t.is_user_defined, SCHEMA_NAME(t.schema_id) AS type_schema, p.max_length, p.precision, p.scale, p.is_output, p.has_default_value, CAST(p.default_value AS nvarchar(max)) AS default_value FROM sys.parameters p JOIN sys.types t ON t.user_type_id = p.user_type_id WHERE p.object_id = ${O} ORDER BY p.parameter_id;
SELECT c.name, t.name AS type_name, t.is_user_defined, SCHEMA_NAME(t.schema_id) AS type_schema, c.max_length, c.precision, c.scale FROM sys.columns c JOIN sys.types t ON t.user_type_id = c.user_type_id WHERE c.object_id = ${O} ORDER BY c.column_id`, db);
  const m = mods[0];
  if (!m) throw new Error(`O módulo CLR de ${full} não foi encontrado em sys.assembly_modules.`);

  const typeSql = (r) => (isTrue(r.is_user_defined) ? q2(r.type_schema, r.type_name) : colType(r));
  // ponytail: padrão de parâmetro binário ou de data depende do texto que o CAST devolve; usar CONVERT com estilo se surgir o caso.
  const param = (p) => `${p.name} ${typeSql(p)}`
    + (isTrue(p.has_default_value) ? ` = ${sqlLiteral(str(p.default_value), colType(p))}` : '')
    + (isTrue(p.is_output) ? ' OUTPUT' : '');
  const args = params.filter((p) => Number(p.parameter_id) > 0).map(param).join(', ');

  const withs = [];
  if (isTrue(m.null_on_null_input)) withs.push('RETURNS NULL ON NULL INPUT');
  const as = num(m.execute_as_principal_id);
  if (as === -2) withs.push('EXECUTE AS OWNER');
  else if (as != null) withs.push(`EXECUTE AS ${qs(m.execute_as_name)}`);

  let head;
  if (type === 'PC') head = `CREATE PROCEDURE ${full}${args ? ' ' + args : ''}`;
  else {
    let returns;
    if (type === 'FT') returns = `TABLE (${cols.map((c) => `${qn(c.name)} ${typeSql(c)}`).join(', ')})`;
    else {
      const ret = params.find((p) => Number(p.parameter_id) === 0);
      if (!ret) throw new Error(`O tipo de retorno de ${full} não foi encontrado em sys.parameters.`);
      returns = typeSql(ret);
    }
    head = `CREATE FUNCTION ${full}(${args}) RETURNS ${returns}`;
  }
  const definition = head + (withs.length ? ` WITH ${withs.join(', ')}` : '')
    + ` AS EXTERNAL NAME ${qn(m.assembly_name)}.${qn(m.assembly_class)}.${qn(m.assembly_method)}`;
  return { schema, name, kind, definition, ansiNulls: true, quotedId: true };
}

/** Gatilho de banco de dados (DDL): definição em sys.sql_modules via sys.triggers sem pai. */
export async function loadDbTrigger(server, db, name) {
  const r = await q(server, `SELECT m.definition, t.is_disabled FROM sys.triggers t JOIN sys.sql_modules m ON m.object_id = t.object_id WHERE t.name = ${qs(name)} AND t.parent_class = 0`, db);
  if (!r.length) {
    const t = await q(server, `SELECT type FROM sys.triggers WHERE name = ${qs(name)} AND parent_class = 0`, db);
    if (String(t[0]?.type || '').trim() === 'TA') throw new Error(`Não há geração de script para o gatilho CLR ${name}.`);
    throw new Error(`O gatilho ${name} não foi encontrado.`);
  }
  return { schema: null, name, kind: 'trigger', definition: String(r[0].definition ?? ''), ansiNulls: true, quotedId: true, disabled: isTrue(r[0].is_disabled) };
}

export async function loadParams(server, db, schema, name) {
  const rows = await q(server, `SELECT p.parameter_id, p.name, t.name AS type_name, t.is_user_defined, p.max_length, p.precision, p.scale, p.is_output, p.has_default_value FROM sys.parameters p JOIN sys.types t ON t.user_type_id = p.user_type_id WHERE p.object_id = ${oid(schema, name)} AND p.parameter_id > 0 ORDER BY p.parameter_id`, db);
  return rows.map((p) => ({ name: p.name, type: isTrue(p.is_user_defined) ? p.type_name : colType(p), output: isTrue(p.is_output), hasDefault: isTrue(p.has_default_value) }));
}

export async function loadSequence(server, db, schema, name) {
  const r = await q(server, `SELECT s.name, CAST(s.start_value AS nvarchar(40)) AS sv, CAST(s.increment AS nvarchar(40)) AS inc, CAST(s.minimum_value AS nvarchar(40)) AS mn, CAST(s.maximum_value AS nvarchar(40)) AS mx, s.is_cycling, s.is_cached, s.cache_size, t.name AS tn FROM sys.sequences s JOIN sys.types t ON t.user_type_id = s.user_type_id WHERE s.object_id = ${oid(schema, name)}`, db);
  if (!r.length) throw new Error(`A sequência ${q2(schema, name)} não existe.`);
  const s = r[0];
  return { schema, name, type: s.tn, start: s.sv, increment: s.inc, min: s.mn, max: s.mx, cycle: isTrue(s.is_cycling), cached: isTrue(s.is_cached), cacheSize: num(s.cache_size) };
}

export async function loadSynonym(server, db, schema, name) {
  const r = await q(server, `SELECT base_object_name FROM sys.synonyms WHERE object_id = ${oid(schema, name)}`, db);
  if (!r.length) throw new Error(`O sinônimo ${q2(schema, name)} não existe.`);
  return { schema, name, base: String(r[0].base_object_name) };
}

export async function loadType(server, db, schema, name) {
  const r = await q(server, `SELECT t.user_type_id, t.name, t.system_type_id, t.max_length, t.precision, t.scale, t.is_nullable, t.is_table_type, b.name AS base_name, tt.type_table_object_id FROM sys.types t LEFT JOIN sys.types b ON b.user_type_id = t.system_type_id AND b.is_user_defined = 0 LEFT JOIN sys.table_types tt ON tt.user_type_id = t.user_type_id WHERE t.name = ${qs(name)} AND SCHEMA_NAME(t.schema_id) = ${qs(schema)}`, db);
  if (!r.length) throw new Error(`O tipo ${q2(schema, name)} não existe.`);
  const t = r[0];
  if (isTrue(t.is_table_type)) {
    const cols = await q(server, `SELECT c.name, b.name AS type_name, c.max_length, c.precision, c.scale, c.is_nullable FROM sys.columns c JOIN sys.types b ON b.user_type_id = c.user_type_id WHERE c.object_id = ${t.type_table_object_id} ORDER BY c.column_id`, db);
    return { schema, name, tableType: true, columns: cols.map((c) => ({ name: c.name, typeSql: bracket(colType(c)), nullable: isTrue(c.is_nullable) })) };
  }
  return { schema, name, tableType: false, baseSql: bracket(typeDisplay(t.base_name, t.max_length, t.precision, t.scale)), nullable: isTrue(t.is_nullable) };
}

const bracket = (spec) => { const p = parseTypeSpec(spec); return `[${p.name}]` + (p.args.length ? `(${p.args.join(', ')})` : ''); };

export async function loadSchema(server, db, name) {
  const r = await q(server, `SELECT s.name, p.name AS owner FROM sys.schemas s LEFT JOIN sys.database_principals p ON p.principal_id = s.principal_id WHERE s.name = ${qs(name)}`, db);
  if (!r.length) throw new Error(`O esquema ${name} não existe.`);
  return { name, owner: str(r[0].owner) };
}

export async function loadUser(server, db, name) {
  const [u, roles] = await qa(server, `SELECT dp.name, dp.default_schema_name, sp.name AS login FROM sys.database_principals dp LEFT JOIN sys.server_principals sp ON sp.sid = dp.sid WHERE dp.name = ${qs(name)};
SELECT r.name FROM sys.database_role_members m JOIN sys.database_principals r ON r.principal_id = m.role_principal_id JOIN sys.database_principals u ON u.principal_id = m.member_principal_id WHERE u.name = ${qs(name)} ORDER BY r.name`, db);
  if (!u.length) throw new Error(`O usuário ${name} não existe.`);
  return { name, login: str(u[0].login), defaultSchema: str(u[0].default_schema_name), roles: roles.map((r) => r.name) };
}

export async function loadRole(server, db, name) {
  const [r, mem] = await qa(server, `SELECT r.name, o.name AS owner FROM sys.database_principals r LEFT JOIN sys.database_principals o ON o.principal_id = r.owning_principal_id WHERE r.name = ${qs(name)} AND r.type = 'R';
SELECT u.name FROM sys.database_role_members m JOIN sys.database_principals r ON r.principal_id = m.role_principal_id JOIN sys.database_principals u ON u.principal_id = m.member_principal_id WHERE r.name = ${qs(name)} ORDER BY u.name`, db);
  if (!r.length) throw new Error(`A função ${name} não existe.`);
  return { name, owner: str(r[0].owner), members: mem.map((x) => x.name) };
}

export async function loadLogin(server, name) {
  const [l, roles] = await qa(server, `SELECT sp.name, sp.type, sp.is_disabled, sp.default_database_name, sp.default_language_name, sl.is_policy_checked, sl.is_expiration_checked FROM sys.server_principals sp LEFT JOIN sys.sql_logins sl ON sl.name = sp.name WHERE sp.name = ${qs(name)};
SELECT r.name FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id JOIN sys.server_principals l ON l.principal_id = m.member_principal_id WHERE l.name = ${qs(name)} ORDER BY r.name`, 'master');
  if (!l.length) throw new Error(`O logon ${name} não existe.`);
  const x = l[0];
  return { name, windows: x.type === 'U', disabled: isTrue(x.is_disabled), defaultDb: str(x.default_database_name), defaultLanguage: str(x.default_language_name), checkPolicy: isTrue(x.is_policy_checked), checkExpiration: isTrue(x.is_expiration_checked), roles: roles.map((r) => r.name).filter((r) => r !== 'public') };
}

export async function loadDatabase(server, name) {
  const [d, f] = await qa(server, `SELECT name, collation_name, compatibility_level, recovery_model_desc, is_read_only, user_access_desc FROM sys.databases WHERE name = ${qs(name)};
SELECT name, physical_name, type_desc, size, max_size, growth, is_percent_growth FROM sys.master_files WHERE database_id = DB_ID(${qs(name)}) ORDER BY file_id`, 'master');
  if (!d.length) throw new Error(`O banco de dados ${name} não existe.`);
  const x = d[0];
  return {
    name, collation: str(x.collation_name), compat: num(x.compatibility_level), recovery: str(x.recovery_model_desc), readOnly: isTrue(x.is_read_only), userAccess: str(x.user_access_desc),
    files: f.map((r) => ({ name: r.name, physical: r.physical_name, type: r.type_desc === 'LOG' ? 'LOG' : 'ROWS', sizeKb: Number(r.size) * 8, maxKb: num(r.max_size) < 0 ? null : Number(r.max_size) * 8, growthKb: Number(r.growth) * 8, growth: Number(r.growth), percent: isTrue(r.is_percent_growth) })),
  };
}

export async function loadJob(server, name) {
  const jid = `(SELECT job_id FROM msdb.dbo.sysjobs WHERE name = ${qs(name)})`;
  const [j, steps, sch] = await qa(server, `SELECT j.name, j.enabled, j.description, j.start_step_id, c.name AS category FROM msdb.dbo.sysjobs j LEFT JOIN msdb.dbo.syscategories c ON c.category_id = j.category_id WHERE j.name = ${qs(name)};
SELECT step_id, step_name, subsystem, command, database_name, on_success_action, on_fail_action, retry_attempts, retry_interval FROM msdb.dbo.sysjobsteps WHERE job_id = ${jid} ORDER BY step_id;
SELECT s.name, s.enabled, s.freq_type, s.freq_interval, s.freq_subday_type, s.freq_subday_interval, s.active_start_date, s.active_end_date, s.active_start_time, s.active_end_time FROM msdb.dbo.sysjobschedules js JOIN msdb.dbo.sysschedules s ON s.schedule_id = js.schedule_id WHERE js.job_id = ${jid} ORDER BY s.schedule_id`, 'msdb');
  if (!j.length) throw new Error(`O trabalho ${name} não existe.`);
  return {
    name, enabled: j[0].enabled, description: str(j[0].description), category: str(j[0].category), startStep: num(j[0].start_step_id) || 1,
    steps: steps.map((s) => ({ id: s.step_id, name: s.step_name, subsystem: s.subsystem, command: String(s.command ?? ''), database: str(s.database_name), onSuccess: s.on_success_action, onFail: s.on_fail_action, retries: num(s.retry_attempts), retryInterval: num(s.retry_interval) })),
    schedules: sch.map((s) => ({ name: s.name, enabled: s.enabled, freqType: s.freq_type, freqInterval: s.freq_interval, subdayType: s.freq_subday_type, subdayInterval: s.freq_subday_interval, startDate: s.active_start_date, endDate: s.active_end_date, startTime: s.active_start_time, endTime: s.active_end_time })),
  };
}

/** Lista de objetos de um banco para o assistente: {tables, views, procedures, functions, types, schemas, users, roles, synonyms, sequences, triggers}. */
export async function listObjects(server, db) {
  const [objs, types, schemas, users, roles, dbTriggers] = await qa(server, `SELECT SCHEMA_NAME(o.schema_id) AS s, o.name, o.type FROM sys.objects o WHERE o.is_ms_shipped = 0 AND o.type IN ('U','V','P','FN','IF','TF','SN','SO') ORDER BY 1, 2;
SELECT SCHEMA_NAME(t.schema_id) AS s, t.name FROM sys.types t WHERE t.is_user_defined = 1 ORDER BY 1, 2;
SELECT name FROM sys.schemas WHERE name NOT IN ('dbo','guest','INFORMATION_SCHEMA','sys') AND name NOT LIKE 'db[_]%' ORDER BY name;
SELECT name FROM sys.database_principals WHERE type IN ('S','U','G') AND name NOT IN ('dbo','guest','INFORMATION_SCHEMA','sys') ORDER BY name;
SELECT name FROM sys.database_principals WHERE type = 'R' AND is_fixed_role = 0 AND name <> 'public' ORDER BY name;
SELECT name FROM sys.triggers WHERE parent_class = 0 ORDER BY name`, db).catch(async () => {
    const [objs, types, schemas, users, roles] = await qa(server, `SELECT SCHEMA_NAME(o.schema_id) AS s, o.name, o.type FROM sys.objects o WHERE o.is_ms_shipped = 0 AND o.type IN ('U','V','P','FN','IF','TF','SN','SO') ORDER BY 1, 2;
SELECT SCHEMA_NAME(t.schema_id) AS s, t.name FROM sys.types t WHERE t.is_user_defined = 1 ORDER BY 1, 2;
SELECT name FROM sys.schemas WHERE name NOT IN ('dbo','guest','INFORMATION_SCHEMA','sys') AND name NOT LIKE 'db[_]%' ORDER BY name;
SELECT name FROM sys.database_principals WHERE type IN ('S','U','G') AND name NOT IN ('dbo','guest','INFORMATION_SCHEMA','sys') ORDER BY name;
SELECT name FROM sys.database_principals WHERE type = 'R' AND is_fixed_role = 0 AND name <> 'public' ORDER BY name`, db);
    return [objs, types, schemas, users, roles, []];
  });
  const pick = (codes, kind) => objs.filter((o) => codes.includes(String(o.type).trim())).map((o) => ({ schema: o.s, name: o.name, kind }));
  return {
    tables: pick(['U'], 'table'), views: pick(['V'], 'view'), procedures: pick(['P'], 'procedure'), functions: pick(['FN', 'IF', 'TF'], 'function'),
    synonyms: pick(['SN'], 'synonym'), sequences: pick(['SO'], 'sequence'),
    types: types.map((t) => ({ schema: t.s, name: t.name, kind: 'type' })),
    schemas: schemas.map((s) => ({ schema: null, name: s.name, kind: 'schema' })),
    users: users.map((u) => ({ schema: null, name: u.name, kind: 'user' })),
    roles: roles.map((r) => ({ schema: null, name: r.name, kind: 'role' })),
    triggers: dbTriggers.map((t) => ({ schema: null, name: t.name, kind: 'trigger', database: true })),
  };
}

/** Ordem de criação das tabelas: referenciadas antes (FKs). Devolve [{schema,name}, ...]. */
export async function fkEdges(server, db) {
  const rows = await q(server, `SELECT SCHEMA_NAME(po.schema_id) AS ps, po.name AS pn, SCHEMA_NAME(ro.schema_id) AS rs, ro.name AS rn FROM sys.foreign_keys fk JOIN sys.objects po ON po.object_id = fk.parent_object_id JOIN sys.objects ro ON ro.object_id = fk.referenced_object_id`, db);
  return rows.map((r) => ({ from: `${r.ps}.${r.pn}`, to: `${r.rs}.${r.rn}` }));
}
