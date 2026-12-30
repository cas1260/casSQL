// Parte pura (sem DOM) do Pesquisador de Objetos: SQL de metadados, rótulos, filtros e descritores de pastas.
// Usada por explorer.js / details.js e testada em ui/tests/explorer.test.mjs.
import { qn, q2, qs, typeDisplay } from './sql.js';

export const SYSTEM_DBS = ['master', 'model', 'msdb', 'tempdb'];
export const NOT_SUPPORTED = 'Não suportado pelo casSQL';

// ---------------------------------------------------------------------------------------------
// Filtros (Configurações de Filtro)
// ---------------------------------------------------------------------------------------------
export const TEXT_OPS = [['contains', 'Contém'], ['notcontains', 'Não contém'], ['equals', 'Igual'], ['notequals', 'Diferente'], ['startswith', 'Começa com'], ['endswith', 'Termina com']];
export const DATE_OPS = [['eq', 'Igual'], ['lt', 'Anterior a'], ['gt', 'Posterior a'], ['between', 'Entre']];
const LIKE_ESC = " ESCAPE N'\\'";

export const likeEscape = (s) => String(s).replace(/[\\%_[]/g, '\\$&');

export function textCond(col, op, value) {
  const v = String(value ?? '');
  if (!v.trim()) return null;
  switch (op) {
    case 'equals': return `${col} = ${qs(v)}`;
    case 'notequals': return `${col} <> ${qs(v)}`;
    case 'startswith': return `${col} LIKE ${qs(likeEscape(v) + '%')}${LIKE_ESC}`;
    case 'endswith': return `${col} LIKE ${qs('%' + likeEscape(v))}${LIKE_ESC}`;
    case 'notcontains': return `${col} NOT LIKE ${qs('%' + likeEscape(v) + '%')}${LIKE_ESC}`;
    default: return `${col} LIKE ${qs('%' + likeEscape(v) + '%')}${LIKE_ESC}`;
  }
}

const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
export function dateCond(col, op, v1, v2) {
  v1 = String(v1 ?? '').trim();
  if (!DATE_RE.test(v1)) return null;
  const d1 = `CAST(${qs(v1)} AS datetime2)`;
  if (op === 'lt') return `${col} < ${d1}`;
  if (op === 'gt') return `${col} >= DATEADD(day, 1, ${d1})`;
  if (op === 'between') {
    v2 = String(v2 ?? '').trim();
    if (!DATE_RE.test(v2)) return null;
    return `${col} >= ${d1} AND ${col} < DATEADD(day, 1, CAST(${qs(v2)} AS datetime2))`;
  }
  return `${col} >= ${d1} AND ${col} < DATEADD(day, 1, ${d1})`;
}

/** filter = {name:{op,value}, schema:{op,value}, owner:{op,value}, created:{op,value,value2}}; cols = expressões SQL. */
export function filterWhere(filter, cols) {
  if (!filter) return '';
  const parts = [];
  for (const k of ['name', 'schema', 'owner']) {
    if (filter[k] && cols[k]) { const c = textCond(cols[k], filter[k].op, filter[k].value); if (c) parts.push(c); }
  }
  if (filter.created && cols.created) {
    const c = dateCond(cols.created, filter.created.op, filter.created.value, filter.created.value2);
    if (c) parts.push(c);
  }
  return parts.map((p) => ` AND (${p})`).join('');
}

export function filterActive(filter) {
  if (!filter) return false;
  return ['name', 'schema', 'owner'].some((k) => filter[k]?.value?.trim()) || DATE_RE.test(String(filter.created?.value ?? '').trim());
}

export function filterSummary(filter) {
  if (!filterActive(filter)) return '';
  const lab = { name: 'Nome', schema: 'Esquema', owner: 'Proprietário' };
  const ops = Object.fromEntries(TEXT_OPS);
  const out = [];
  for (const k of ['name', 'schema', 'owner']) if (filter[k]?.value?.trim()) out.push(`${lab[k]} ${ops[filter[k].op]?.toLowerCase() || 'contém'} "${filter[k].value}"`);
  if (DATE_RE.test(String(filter.created?.value ?? '').trim())) {
    const o = Object.fromEntries(DATE_OPS)[filter.created.op]?.toLowerCase() || 'igual';
    out.push(`Data de criação ${o} ${filter.created.value}${filter.created.op === 'between' ? ' e ' + filter.created.value2 : ''}`);
  }
  return out.join('; ');
}

// ---------------------------------------------------------------------------------------------
// SQL de metadados
// ---------------------------------------------------------------------------------------------
export const oid = (schema, name) => `OBJECT_ID(${qs(q2(schema, name))})`;

export const sqlDatabases = (filter) => 'SELECT d.name, d.database_id, d.state_desc, d.is_read_only, d.user_access_desc, d.recovery_model_desc, '
  + 'd.collation_name, d.compatibility_level, d.create_date, SUSER_SNAME(d.owner_sid) AS owner FROM sys.databases d WHERE d.source_database_id IS NULL'
  + filterWhere(filter, { name: 'd.name', owner: 'SUSER_SNAME(d.owner_sid)', created: 'd.create_date' }) + ' ORDER BY d.name';
export const sqlSnapshots = () => 'SELECT d.name, d.database_id, d.state_desc, d.is_read_only, d.user_access_desc, d.create_date FROM sys.databases d WHERE d.source_database_id IS NOT NULL ORDER BY d.name';

/** Pastas de objetos com esquema. spec: {types:[...], system?:bool, view?:'sys.system_views'}. */
export const OBJECT_FOLDERS = {
  tables: { types: ['U'], item: 'table' },
  'tables-system': { types: ['S'], system: true, item: 'table' },
  views: { types: ['V'], item: 'view' },
  'views-system': { view: 'sys.system_views', item: 'view', system: true },
  synonyms: { types: ['SN'], item: 'synonym' },
  procedures: { types: ['P', 'PC', 'RF', 'X'], item: 'procedure' },
  'procedures-system': { types: ['P', 'PC', 'RF', 'X'], system: true, item: 'procedure' },
  'functions-table': { types: ['IF', 'TF', 'FT'], item: 'function' },
  'functions-scalar': { types: ['FN', 'FS'], item: 'function' },
  'functions-aggregate': { types: ['AF'], item: 'function' },
  'functions-system': { types: ['FN', 'FS', 'IF', 'TF', 'FT', 'AF'], system: true, item: 'function' },
  sequences: { types: ['SO'], item: 'sequence' },
  rules: { types: ['R'], item: 'rule' },
  defaults: { types: ['D'], item: 'default', extra: ' AND o.parent_object_id = 0' },
};

export function objectsSql(folder, filter) {
  const sp = OBJECT_FOLDERS[folder];
  if (!sp) throw new Error('Pasta de objetos desconhecida: ' + folder);
  const cols = { name: 'o.name', schema: 's.name', owner: 'USER_NAME(ISNULL(o.principal_id, s.principal_id))', created: 'o.create_date' };
  const w = filterWhere(filter, cols);
  const sel = 'SELECT s.name AS [schema], o.name, o.object_id, o.create_date, o.modify_date, o.type, USER_NAME(ISNULL(o.principal_id, s.principal_id)) AS owner';
  if (sp.view) return `${sel} FROM ${sp.view} o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE 1 = 1${w} ORDER BY s.name, o.name`;
  const list = sp.types.map(qs).join(', ');
  return `${sel} FROM ${sp.system ? 'sys.all_objects' : 'sys.objects'} o JOIN sys.schemas s ON s.schema_id = o.schema_id `
    + `WHERE o.type IN (${list}) AND o.is_ms_shipped = ${sp.system ? 1 : 0}${sp.extra || ''}${w} ORDER BY s.name, o.name`;
}

/** ledger_type: 2 = atualizável, 3 = só inclusão. */
export const sqlLedgerTables = () => 'SELECT s.name AS [schema], t.name, t.object_id, t.create_date, t.modify_date, t.type, t.ledger_type, t.ledger_type_desc, '
  + 'USER_NAME(ISNULL(t.principal_id, s.principal_id)) AS owner FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id '
  + 'WHERE t.ledger_type IN (2, 3) AND t.is_dropped_ledger_table = 0 ORDER BY s.name, t.name';

export const sqlColumns = (schema, name) => 'SELECT c.column_id, c.name, ty.name AS type_name, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.is_computed, '
  + 'ty.is_user_defined, CASE WHEN pk.column_id IS NOT NULL THEN 1 ELSE 0 END AS is_pk, CASE WHEN fk.parent_column_id IS NOT NULL THEN 1 ELSE 0 END AS is_fk '
  + 'FROM sys.columns c JOIN sys.types ty ON ty.user_type_id = c.user_type_id '
  + 'LEFT JOIN (SELECT ic.object_id, ic.column_id FROM sys.index_columns ic JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id WHERE i.is_primary_key = 1) pk '
  + 'ON pk.object_id = c.object_id AND pk.column_id = c.column_id '
  + 'LEFT JOIN (SELECT DISTINCT parent_object_id, parent_column_id FROM sys.foreign_key_columns) fk ON fk.parent_object_id = c.object_id AND fk.parent_column_id = c.column_id '
  + `WHERE c.object_id = ${oid(schema, name)} ORDER BY c.column_id`;

export const sqlKeys = (schema, name) => [
  `SELECT k.name, k.type FROM sys.key_constraints k WHERE k.parent_object_id = ${oid(schema, name)} ORDER BY k.name`,
  `SELECT f.name, 'F' AS type FROM sys.foreign_keys f WHERE f.parent_object_id = ${oid(schema, name)} ORDER BY f.name`,
].join(';\n');

export const sqlConstraints = (schema, name) => [
  `SELECT k.name, 'C' AS type, k.definition, k.is_disabled FROM sys.check_constraints k WHERE k.parent_object_id = ${oid(schema, name)} ORDER BY k.name`,
  `SELECT k.name, 'D' AS type, k.definition, 0 AS is_disabled FROM sys.default_constraints k WHERE k.parent_object_id = ${oid(schema, name)} ORDER BY k.name`,
].join(';\n');

export const sqlTableTriggers = (schema, name) => 'SELECT t.name, t.is_disabled, t.is_instead_of_trigger FROM sys.triggers t '
  + `WHERE t.parent_class = 1 AND t.parent_id = ${oid(schema, name)} ORDER BY t.name`;

export const sqlIndexes = (schema, name) => 'SELECT i.index_id, i.name, i.type_desc, i.is_unique, i.is_primary_key, i.is_unique_constraint, i.is_disabled, i.fill_factor, i.has_filter, i.filter_definition '
  + `FROM sys.indexes i WHERE i.object_id = ${oid(schema, name)} AND i.index_id > 0 AND i.name IS NOT NULL ORDER BY i.index_id`;

export const sqlIndexColumns = (schema, name, indexName) => 'SELECT ic.key_ordinal, ic.is_descending_key, ic.is_included_column, c.name '
  + 'FROM sys.index_columns ic JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id '
  + 'JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id '
  + `WHERE ic.object_id = ${oid(schema, name)} AND i.name = ${qs(indexName)} ORDER BY ic.is_included_column, ic.key_ordinal, ic.index_column_id`;

export const sqlStats = (schema, name) => 'SELECT s.name, s.auto_created, s.user_created FROM sys.stats s '
  + `WHERE s.object_id = ${oid(schema, name)} AND s.name IS NOT NULL ORDER BY s.name`;

export const sqlParams = (schema, name) => 'SELECT p.parameter_id, p.name, ty.name AS type_name, p.max_length, p.precision, p.scale, p.is_output, p.has_default_value '
  + 'FROM sys.parameters p JOIN sys.types ty ON ty.user_type_id = p.user_type_id '
  + `WHERE p.object_id = ${oid(schema, name)} AND p.parameter_id > 0 ORDER BY p.parameter_id`;

export const sqlDbTriggers = () => 'SELECT t.name, t.is_disabled FROM sys.triggers t WHERE t.parent_class = 0 ORDER BY t.name';

export const sqlTypes = (kind) => {
  const w = { system: 't.is_user_defined = 0', udt: 't.is_user_defined = 1 AND t.is_table_type = 0 AND t.is_assembly_type = 0', table: 't.is_table_type = 1', clr: 't.is_assembly_type = 1' }[kind];
  return `SELECT s.name AS [schema], t.name, t.system_type_id, t.max_length, t.precision, t.scale, t.is_nullable, t.is_table_type, t.is_user_defined FROM sys.types t JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE ${w} ORDER BY s.name, t.name`;
};

export const sqlUsers = (filter) => 'SELECT p.name, p.type, p.type_desc, p.create_date, p.default_schema_name FROM sys.database_principals p '
  + `WHERE p.type IN ('S', 'U', 'G', 'E', 'X', 'C', 'K')${filterWhere(filter, { name: 'p.name', created: 'p.create_date' })} ORDER BY p.name`;
export const sqlRoles = () => "SELECT p.name, p.is_fixed_role, p.create_date FROM sys.database_principals p WHERE p.type = 'R' ORDER BY p.is_fixed_role DESC, p.name";
export const sqlAppRoles = () => "SELECT p.name, p.create_date FROM sys.database_principals p WHERE p.type = 'A' ORDER BY p.name";
export const sqlSchemas = () => 'SELECT s.name, s.schema_id, USER_NAME(s.principal_id) AS owner FROM sys.schemas s ORDER BY s.name';
export const SIMPLE_NAME_SQL = {
  assemblies: 'SELECT name FROM sys.assemblies ORDER BY name',
  'xml-schemas': 'SELECT s.name AS [schema], x.name FROM sys.xml_schema_collections x JOIN sys.schemas s ON s.schema_id = x.schema_id WHERE x.xml_collection_id > 65535 ORDER BY s.name, x.name',
  fulltext: 'SELECT name FROM sys.fulltext_catalogs ORDER BY name',
  'partition-schemes': 'SELECT name FROM sys.partition_schemes ORDER BY name',
  'partition-functions': 'SELECT name FROM sys.partition_functions ORDER BY name',
  'asym-keys': 'SELECT name FROM sys.asymmetric_keys ORDER BY name',
  certificates: 'SELECT name FROM sys.certificates ORDER BY name',
  'sym-keys': 'SELECT name FROM sys.symmetric_keys ORDER BY name',
  'db-audit-specs': 'SELECT name FROM sys.database_audit_specifications ORDER BY name',
  'security-policies': 'SELECT name FROM sys.security_policies ORDER BY name',
  providers: 'SELECT name FROM sys.cryptographic_providers ORDER BY name',
  audits: 'SELECT name FROM sys.server_audits ORDER BY name',
  'audit-specs': 'SELECT name FROM sys.server_audit_specifications ORDER BY name',
  'server-triggers': 'SELECT name, is_disabled FROM sys.server_triggers ORDER BY name',
  endpoints: 'SELECT name, type_desc, state_desc FROM sys.endpoints ORDER BY name',
  credentials: 'SELECT name, credential_identity FROM sys.credentials ORDER BY name',
  'backup-devices': 'SELECT name, physical_name FROM sys.backup_devices ORDER BY name',
  'linked-servers': 'SELECT name, product, data_source FROM sys.servers WHERE is_linked = 1 ORDER BY name',
  'server-roles': "SELECT name, is_fixed_role FROM sys.server_principals WHERE type = 'R' ORDER BY is_fixed_role DESC, name",
  proxies: 'SELECT name, enabled FROM msdb.dbo.sysproxies ORDER BY name',
  operators: 'SELECT name, enabled FROM msdb.dbo.sysoperators ORDER BY name',
  alerts: 'SELECT name, enabled FROM msdb.dbo.sysalerts ORDER BY name',
};
export const sqlLogins = (filter) => "SELECT p.name, p.type, p.type_desc, p.is_disabled, p.create_date, p.default_database_name FROM sys.server_principals p "
  + `WHERE p.type IN ('S', 'U', 'G', 'C', 'K')${filterWhere(filter, { name: 'p.name', created: 'p.create_date' })} ORDER BY p.name`;
export const sqlJobs = (filter) => 'SELECT j.name, j.enabled, j.date_created FROM msdb.dbo.sysjobs j WHERE 1 = 1'
  + `${filterWhere(filter, { name: 'j.name', created: 'j.date_created' })} ORDER BY j.name`;
export const sqlAgentRunning = () => "SELECT CAST(value_in_use AS int) AS v FROM sys.configurations WHERE name = N'Agent XPs'";
export const sqlErrorLogs = () => 'EXEC sp_enumerrorlogs';
export const sqlHaAccess = () => "SELECT CAST(SERVERPROPERTY('IsHadrEnabled') AS INT) AS enabled, HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE') AS allowed";
export const sqlReplicas = () => 'SELECT r.replica_server_name AS name, s.raft_node_id, s.role_desc, s.connected_state_desc, s.is_local FROM sys.availability_replicas r '
  + 'JOIN sys.dm_hadr_availability_replica_states s ON s.replica_id = r.replica_id ORDER BY s.raft_node_id';

/** Pastas do Service Broker; cada uma tem a subpasta "<pasta>-system". */
export const BROKER_FOLDERS = {
  'message-types': { item: 'message-type', icon: 'type', system: 'Tipos de Mensagem do Sistema', sql: 'SELECT name FROM sys.service_message_types ORDER BY name' },
  contracts: { item: 'contract', icon: 'file', system: 'Contratos do Sistema', sql: 'SELECT name FROM sys.service_contracts ORDER BY name' },
  queues: { item: 'queue', icon: 'grid', system: 'Filas do Sistema',
    sql: 'SELECT s.name AS [schema], q.name, q.object_id, q.is_ms_shipped, q.is_receive_enabled, q.is_enqueue_enabled FROM sys.service_queues q JOIN sys.schemas s ON s.schema_id = q.schema_id ORDER BY s.name, q.name' },
  services: { item: 'service', icon: 'linked', system: 'Serviços do Sistema', sql: 'SELECT name FROM sys.services ORDER BY name' },
};
/** Tipos, contratos e serviços não têm is_ms_shipped: o de sistema é reconhecido pelo nome. */
export const isBrokerSystemName = (name) => name === 'DEFAULT' || /^https?:\/\/schemas\.microsoft\.com\//i.test(name);

/** Linhas e espaço por objeto de um banco (para Detalhes e Propriedades). */
export const sqlTableSpace = (schema, name) => 'SELECT SUM(CASE WHEN index_id IN (0, 1) THEN row_count ELSE 0 END) AS row_count, '
  + 'SUM(reserved_page_count) * 8 AS reserved_kb, SUM(used_page_count) * 8 AS used_kb, '
  + 'SUM(CASE WHEN index_id IN (0, 1) THEN used_page_count ELSE 0 END) * 8 AS data_kb '
  + `FROM sys.dm_db_partition_stats WHERE object_id = ${oid(schema, name)}`;
export const sqlAllTableSpace = () => 'SELECT object_id, SUM(CASE WHEN index_id IN (0, 1) THEN row_count ELSE 0 END) AS row_count, SUM(used_page_count) * 8 AS used_kb '
  + 'FROM sys.dm_db_partition_stats GROUP BY object_id';

// ---------------------------------------------------------------------------------------------
// Rótulos
// ---------------------------------------------------------------------------------------------
const bool = (v) => v === true || v === 1 || v === '1' || v === 'true';
export const isTrue = bool;

export function columnType(r) {
  return bool(r.is_user_defined) ? r.type_name : typeDisplay(r.type_name, r.max_length, r.precision, r.scale);
}

/** Id (PK, int, não nulo) · Total (decimal(10,2), nulo) · Calc (Computado, int, nulo) */
export function columnLabel(r) {
  const parts = [];
  if (bool(r.is_pk)) parts.push('PK');
  if (bool(r.is_fk)) parts.push('FK');
  if (bool(r.is_computed)) parts.push('Computado');
  parts.push(columnType(r), bool(r.is_nullable) ? 'nulo' : 'não nulo');
  return `${r.name} (${parts.join(', ')})`;
}
export const columnIcon = (r) => (bool(r.is_pk) ? 'key' : bool(r.is_fk) ? 'fkey' : 'column');

export function indexKind(r) {
  const cl = String(r.type_desc || '').toUpperCase() === 'CLUSTERED';
  const nc = String(r.type_desc || '').toUpperCase() === 'NONCLUSTERED';
  const where = cl ? 'Clusterizado' : nc ? 'Não Clusterizado' : String(r.type_desc || '');
  if (bool(r.is_primary_key)) return where;
  return `${bool(r.is_unique) ? 'Exclusivo' : 'Não Exclusivo'}, ${where}`;
}
export const indexLabel = (r) => `${r.name} (${indexKind(r)})${bool(r.is_disabled) ? ' (desabilitado)' : ''}`;

export function paramLabel(r) {
  const t = bool(r.is_user_defined) ? r.type_name : typeDisplay(r.type_name, r.max_length, r.precision, r.scale);
  return `${r.name} (${t}, ${bool(r.is_output) ? 'Entrada/Saída' : 'Entrada'}, ${bool(r.has_default_value) ? 'Com padrão' : 'Sem padrão'})`;
}

export function databaseLabel(r) {
  const st = [];
  const state = String(r.state_desc || 'ONLINE').toUpperCase();
  if (state !== 'ONLINE') st.push({ OFFLINE: 'Offline', RESTORING: 'Restaurando', RECOVERING: 'Recuperando', SUSPECT: 'Suspeito', EMERGENCY: 'Emergência', RECOVERY_PENDING: 'Recuperação Pendente' }[state] || state);
  if (bool(r.is_read_only)) st.push('Somente Leitura');
  const ua = String(r.user_access_desc || '').toUpperCase();
  if (ua === 'SINGLE_USER') st.push('Usuário Único');
  else if (ua === 'RESTRICTED_USER') st.push('Acesso Restrito');
  return st.length ? `${r.name} (${st.join(', ')})` : r.name;
}
export const databaseOffline = (r) => String(r.state_desc || 'ONLINE').toUpperCase() !== 'ONLINE';

export const objectLabel = (r) => `${r.schema}.${r.name}`;

// ---------------------------------------------------------------------------------------------
// Descritores de nós. {kind, folder?, label, icon, expandable, ...identidade}
// ---------------------------------------------------------------------------------------------
const F = (folder, label, extra = {}) => ({ kind: 'folder', folder, label, icon: 'folder', expandable: true, ...extra });
const EMPTY = (label) => F('empty', label);
const WARN = (label) => F('warn', label);
export const infoNode = (label, error = false) => ({ kind: error ? 'error' : 'info', label, icon: error ? 'error' : 'info', expandable: false, italic: true });

export const serverChildren = () => [
  F('databases', 'Bancos de Dados'), F('security', 'Segurança'), F('server-objects', 'Objetos de Servidor'),
  WARN('Replicação'), F('availability', 'Always On Alta Disponibilidade'), F('management', 'Gerenciamento'),
  WARN('Integration Services Catalogs'), { kind: 'agent', label: 'SQL Server Agent', icon: 'agent', expandable: true },
];
export const securityChildren = () => [F('logins', 'Logons'), F('server-roles', 'Funções de Servidor'), F('credentials', 'Credenciais'),
  F('providers', 'Provedores de Criptografia'), F('audits', 'Auditorias'), F('audit-specs', 'Especificações de Auditoria de Servidor')];
export const serverObjectsChildren = () => [F('backup-devices', 'Dispositivos de Backup'), F('endpoints', 'Pontos de Extremidade'),
  F('linked-servers', 'Servidores Vinculados'), F('server-triggers', 'Gatilhos')];
export const managementChildren = () => [WARN('Políticas'), WARN('Gerenciamento de Dados'), F('error-logs', 'Logs do SQL Server'), WARN('Coleta de Dados')];
export const agentChildren = () => [F('jobs', 'Trabalhos'), { kind: 'job-activity', label: 'Monitor de Atividade de Trabalho', icon: 'activity', expandable: false },
  F('alerts', 'Alertas'), F('operators', 'Operadores'), F('proxies', 'Proxies'), WARN('Logs de Erros')];

export const availabilityChildren = (rows, { enabled, allowed }) => [
  { kind: 'ha-dashboard', label: 'Painel do Cluster', icon: 'activity', expandable: false },
  ...(!bool(enabled) ? [infoNode('Para configurar o Always On, defina cluster.mode como raft no arquivo de configuração do casSQL.')]
    : !bool(allowed) ? [infoNode('É necessária a permissão VIEW SERVER STATE para ver o cluster.')]
    : rows.map((r) => {
      const name = r.name ?? `Nó ${r.raft_node_id}`;
      const role = { PRIMARY: 'Primária', SECONDARY: 'Secundária', RESOLVING: 'Resolvendo' }[r.role_desc] ?? 'Desconhecido';
      const down = r.connected_state_desc === 'DISCONNECTED';
      const details = [role, down ? 'Desconectada' : '', bool(r.is_local) ? 'Nó local' : ''].filter(Boolean).join(', ');
      return { kind: 'ha-replica', name, icon: down ? 'serverOff' : 'server', expandable: false, label: `${name} (${details})` };
    })),
];
export const databasesChildren = () => [F('databases-system', 'Bancos de Dados do Sistema'), F('snapshots', 'Instantâneos de Banco de Dados')];

export const queryStoreChildren = () => [['top', 'Maior consumo'], ['regressed', 'Consultas em regressão']]
  .map(([name, label]) => ({ kind: 'query-report', name, label, icon: 'report', expandable: false }));

export const databaseChildren = (db) => [
  F('diagrams', 'Diagramas de Banco de Dados'), F('tables', 'Tabelas'), F('views', 'Exibições'), EMPTY('Recursos Externos'),
  F('ledger-tables', 'Tabelas de Livro-Razão'), F('synonyms', 'Sinônimos'), F('programmability', 'Programação'), ...(SYSTEM_DBS.includes(String(db ?? '').toLowerCase()) ? [] : [F('query-store', 'Repositório de Consultas')]),
  F('service-broker', 'Service Broker'), F('storage', 'Armazenamento'), F('db-security', 'Segurança'),
];
export const serviceBrokerChildren = () => [F('message-types', 'Tipos de Mensagem'), F('contracts', 'Contratos'), F('queues', 'Filas'), F('services', 'Serviços')];
export const tablesChildren = () => [F('tables-system', 'Tabelas do Sistema'), EMPTY('Tabelas FileTables'), EMPTY('Tabelas Externas'), EMPTY('Tabelas de Grafo')];
export const viewsChildren = () => [F('views-system', 'Exibições do Sistema')];
export const programmabilityChildren = () => [F('procedures', 'Procedimentos Armazenados'), F('functions', 'Funções'), F('db-triggers', 'Gatilhos de Banco de Dados'),
  F('assemblies', 'Assemblies'), F('types', 'Tipos'), F('rules', 'Regras'), F('defaults', 'Padrões'), F('sequences', 'Sequências')];
export const proceduresChildren = () => [F('procedures-system', 'Procedimentos Armazenados do Sistema')];
export const functionsChildren = () => [F('functions-table', 'Funções com Valor de Tabela'), F('functions-scalar', 'Funções com Valor Escalar'),
  F('functions-aggregate', 'Funções de Agregação'), F('functions-system', 'Funções do Sistema')];
export const typesChildren = () => [F('types-system', 'Tipos de Dados do Sistema'), F('types-udt', 'Tipos de Dados Definidos pelo Usuário'),
  F('types-table', 'Tipos de Tabela Definidos pelo Usuário'), F('types-clr', 'Tipos Definidos pelo Usuário'), F('xml-schemas', 'Coleções de Esquemas XML')];
export const storageChildren = () => [F('fulltext', 'Catálogos de Texto Completo'), F('partition-schemes', 'Esquemas de Partição'), F('partition-functions', 'Funções de Partição')];
export const dbSecurityChildren = () => [F('users', 'Usuários'), F('roles', 'Fun\u00e7\u00f5es'), F('schemas', 'Esquemas'), F('asym-keys', 'Chaves Assimétricas'),
  F('certificates', 'Certificados'), F('sym-keys', 'Chaves Simétricas'), WARN('Chaves de Criptografia de Banco de Dados'),
  F('db-audit-specs', 'Especificações de Auditoria do Banco de Dados'), F('security-policies', 'Políticas de Segurança')];
export const rolesChildren = () => [F('db-roles', 'Funções de Banco de Dados'), F('app-roles', 'Funções de Aplicativo')];

export const tableChildren = () => [F('columns', 'Colunas'), F('keys', 'Chaves'), F('constraints', 'Restrições'), F('table-triggers', 'Gatilhos'), F('indexes', 'Índices'), F('stats', 'Estatísticas')];
export const viewChildren = () => [F('columns', 'Colunas'), F('table-triggers', 'Gatilhos'), F('indexes', 'Índices'), F('stats', 'Estatísticas')];
export const routineChildren = () => [F('parameters', 'Parâmetros')];

/** Pastas cujo conteúdo é filtrável (Configurações de Filtro). */
export const FILTERABLE = {
  databases: ['name', 'owner', 'created'],
  tables: ['name', 'schema', 'owner', 'created'], views: ['name', 'schema', 'owner', 'created'], synonyms: ['name', 'schema', 'owner', 'created'],
  procedures: ['name', 'schema', 'owner', 'created'], functions: ['name', 'schema', 'owner', 'created'],
  'functions-table': ['name', 'schema', 'owner', 'created'], 'functions-scalar': ['name', 'schema', 'owner', 'created'], 'functions-aggregate': ['name', 'schema', 'owner', 'created'],
  users: ['name', 'created'], logins: ['name', 'created'], jobs: ['name', 'created'],
};

/** Texto inserido no editor ao arrastar o nó. */
export function dragText(node) {
  switch (node.kind) {
    case 'server': return node.name || node.label;
    case 'table': case 'view': case 'procedure': case 'function': case 'synonym': case 'sequence': case 'type': case 'queue':
      return node.schema ? q2(node.schema, node.name) : qn(node.name);
    case 'parameter': return node.name;
    case 'column': case 'database': case 'user': case 'role': case 'schema': case 'login': case 'server-role': case 'key': case 'constraint': case 'index': case 'trigger': case 'statistic': case 'message-type': case 'contract': case 'service':
      return qn(node.name);
    default: return null;
  }
}
/** Lista "[Id], [Nome]" para arrastar a pasta Colunas. */
export const columnsDragText = (colNames) => colNames.map(qn).join(', ');
