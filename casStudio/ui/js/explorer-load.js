// Carregamento dos filhos de cada nó do Pesquisador de Objetos (usado pela árvore e pelos Detalhes).
// n = {server, db, kind, folder, schema, name, parentName}; devolve descritores de nó (ver explorer-meta.js).
import { studio } from './studio.js';
import * as M from './explorer-meta.js';
import { logFiles, logFileLabel, logErrorText, isPermissionError } from './admin/server-pure.js';

const DB_SCOPED = new Set(['assemblies', 'xml-schemas', 'fulltext', 'partition-schemes', 'partition-functions', 'asym-keys', 'certificates', 'sym-keys', 'db-audit-specs', 'security-policies']);
const FIXED_ROLE_SCHEMAS = ['db_owner', 'db_accessadmin', 'db_securityadmin', 'db_ddladmin', 'db_backupoperator', 'db_datareader', 'db_datawriter', 'db_denydatareader', 'db_denydatawriter'];
const OBJ_EXPAND = new Set(['table', 'view', 'procedure', 'function']);
const OBJ_ICON = { rule: 'constraint', default: 'constraint' };

export const rowBool = M.isTrue;

const CLR_TYPES = new Set(['PC', 'FS', 'FT', 'AF', 'TA']);

function objDesc(item, r) {
  const objectType = String(r.type || '').trim();
  const clr = CLR_TYPES.has(objectType);
  return {
    kind: item, label: M.objectLabel(r) + (clr ? ' (CLR)' : ''), icon: clr ? 'file' : OBJ_ICON[item] || item, expandable: OBJ_EXPAND.has(item),
    schema: r.schema, name: r.name, objectType, extra: r,
  };
}

const NAME_KIND = {
  assemblies: ['assembly', 'file'], 'xml-schemas': ['xml-schema', 'file'], fulltext: ['fulltext', 'file'],
  'partition-schemes': ['partition-scheme', 'file'], 'partition-functions': ['partition-function', 'function'],
  'asym-keys': ['asym-key', 'key'], certificates: ['certificate', 'certificate'], 'sym-keys': ['sym-key', 'key'],
  'db-audit-specs': ['audit-spec', 'file'], 'security-policies': ['security-policy', 'security'], providers: ['provider', 'security'],
  audits: ['audit', 'file'], 'audit-specs': ['audit-spec', 'file'], 'server-triggers': ['server-trigger', 'trigger'],
  endpoints: ['endpoint', 'linked'], credentials: ['credential', 'credential'], 'backup-devices': ['backup-device', 'device'],
  'linked-servers': ['linked-server', 'linked'], 'server-roles': ['server-role', 'role'],
  proxies: ['proxy', 'user'], operators: ['operator', 'operator'], alerts: ['alert', 'alert'],
};

function nameDescs(folder, rows) {
  const [kind, ic] = NAME_KIND[folder];
  return rows.map((r) => {
    const disabled = (r.is_disabled != null && rowBool(r.is_disabled)) || (r.enabled != null && !rowBool(r.enabled));
    const sch = r.schema ? `${r.schema}.` : '';
    return { kind, label: sch + r.name, icon: ic, expandable: false, schema: r.schema || null, name: r.name, extra: r, disabled,
      system: rowBool(r.is_fixed_role) || (folder === 'server-roles' && r.name === 'public') };
  });
}

async function agentLabel(server) {
  try {
    const r = await studio.query(server, M.sqlAgentRunning());
    return Number(r[0]?.v) === 1 ? 'SQL Server Agent (Em execução)' : 'SQL Server Agent (XPs do Agent desabilitadas)';
  } catch (e) {
    const fatal = (e?.response?.messages || []).some((m) => m.kind === 'error' && Number(m.severity) >= 20);
    if (e?.name === 'SqlError' && !fatal) return 'SQL Server Agent';
    throw e; // conexão caída: o Pesquisador marca o servidor como desconectado
  }
}

async function listDiagrams(server, db) {
  try {
    const r = await studio.invoke('./diagram.js', 'listDiagrams', server, db);
    return Array.isArray(r) ? r : [];
  } catch { return []; }
}

export async function childrenOf(n, filter) {
  const S = n.server;
  const opt = n.db ? { db: n.db } : {};
  const q = (sql) => studio.query(S, sql, opt);
  const qa = (sql) => studio.queryAll(S, sql, opt);
  switch (n.kind) {
    case 'server': {
      const list = M.serverChildren();
      const ag = list.find((x) => x.kind === 'agent');
      ag.label = await agentLabel(S);
      return list;
    }
    case 'agent': return M.agentChildren();
    case 'database': return M.databaseChildren(n.db);
    case 'table': return M.tableChildren();
    case 'view': return M.viewChildren();
    case 'procedure': case 'function': return M.routineChildren();
    case 'folder': break;
    default: return [];
  }

  const f = n.folder;
  if (M.OBJECT_FOLDERS[f]) {
    const sp = M.OBJECT_FOLDERS[f];
    const head = f === 'tables' ? M.tablesChildren() : f === 'views' ? M.viewsChildren() : f === 'procedures' ? M.proceduresChildren() : [];
    const rows = await q(M.objectsSql(f, filter));
    return [...head, ...rows.map((r) => ({ ...objDesc(sp.item, r), system: !!sp.system }))];
  }
  const broker = String(f).replace(/-system$/, '');
  if (M.BROKER_FOLDERS[broker]) {
    const sp = M.BROKER_FOLDERS[broker];
    const system = f !== broker;
    const isSystem = (r) => (sp.item === 'queue' ? rowBool(r.is_ms_shipped) : M.isBrokerSystemName(r.name));
    const rows = (await q(sp.sql)).filter((r) => isSystem(r) === system);
    const head = system ? [] : [{ kind: 'folder', folder: `${f}-system`, label: sp.system, icon: 'folder', expandable: true }];
    return [...head, ...rows.map((r) => ({
      kind: sp.item, label: r.schema ? M.objectLabel(r) : r.name, icon: sp.icon, expandable: false,
      schema: r.schema || null, name: r.name, extra: r, system,
      disabled: sp.item === 'queue' && !(rowBool(r.is_receive_enabled) && rowBool(r.is_enqueue_enabled)),
    }))];
  }
  const colsOf = () => [n.schema, n.parentName ?? n.name];
  switch (f) {
    case 'service-broker': return M.serviceBrokerChildren();
    case 'query-store': return M.queryStoreChildren();
    case 'security': return M.securityChildren();
    case 'server-objects': return M.serverObjectsChildren();
    case 'management': return M.managementChildren();
    case 'availability': {
      const [access = {}] = await studio.query(S, M.sqlHaAccess());
      const rows = rowBool(access.enabled) && rowBool(access.allowed) ? await studio.query(S, M.sqlReplicas()) : [];
      return M.availabilityChildren(rows, access);
    }
    case 'programmability': return M.programmabilityChildren();
    case 'functions': return M.functionsChildren();
    case 'types': return M.typesChildren();
    case 'storage': return M.storageChildren();
    case 'db-security': return M.dbSecurityChildren();
    case 'roles': return M.rolesChildren();
    case 'warn': return [M.infoNode(M.NOT_SUPPORTED)];
    case 'empty': return [];
    case 'databases': {
      const rows = await studio.query(S, M.sqlDatabases(filter));
      return [...M.databasesChildren(), ...rows.filter((r) => !M.SYSTEM_DBS.includes(String(r.name).toLowerCase())).map(dbDesc)];
    }
    case 'databases-system':
      return (await studio.query(S, M.sqlDatabases(null))).filter((r) => M.SYSTEM_DBS.includes(String(r.name).toLowerCase())).map(dbDesc);
    case 'snapshots': return (await studio.query(S, M.sqlSnapshots())).map((r) => ({ ...dbDesc(r), snapshot: true }));
    case 'diagrams': {
      const list = await listDiagrams(S, n.db);
      return list.map((d) => ({ kind: 'diagram', label: d.name, icon: 'diagram', expandable: false, name: d.name, extra: d }));
    }
    case 'ledger-tables':
      return (await q(M.sqlLedgerTables())).map((r) => ({ ...objDesc('table', r), label: `${M.objectLabel(r)} (${r.ledger_type_desc})` }));
    case 'columns': {
      const [s, t] = colsOf();
      return (await q(M.sqlColumns(s, t))).map((r) => ({ kind: 'column', label: M.columnLabel(r), icon: M.columnIcon(r), expandable: false, schema: s, name: r.name, parentName: t, extra: r }));
    }
    case 'keys': {
      const [s, t] = colsOf();
      const [k, fk] = await qa(M.sqlKeys(s, t));
      return [...k, ...fk].map((r) => ({ kind: 'key', label: r.name, icon: r.type === 'PK' ? 'key' : r.type === 'UQ' ? 'key' : 'fkey', expandable: false, schema: s, name: r.name, parentName: t, objectType: r.type, extra: r }));
    }
    case 'constraints': {
      const [s, t] = colsOf();
      const [c, d] = await qa(M.sqlConstraints(s, t));
      return [...c, ...d].map((r) => ({ kind: 'constraint', label: r.name, icon: 'constraint', expandable: false, schema: s, name: r.name, parentName: t, objectType: r.type, extra: r, disabled: rowBool(r.is_disabled) }));
    }
    case 'table-triggers': {
      const [s, t] = colsOf();
      return (await q(M.sqlTableTriggers(s, t))).map((r) => ({ kind: 'trigger', label: r.name, icon: 'trigger', expandable: false, schema: s, name: r.name, parentName: t, objectType: 'TR', extra: r, disabled: rowBool(r.is_disabled) }));
    }
    case 'indexes': {
      const [s, t] = colsOf();
      return (await q(M.sqlIndexes(s, t))).map((r) => ({ kind: 'index', label: M.indexLabel(r), icon: 'index', expandable: false, schema: s, name: r.name, parentName: t, extra: r, disabled: rowBool(r.is_disabled) }));
    }
    case 'stats': {
      const [s, t] = colsOf();
      return (await q(M.sqlStats(s, t))).map((r) => ({ kind: 'statistic', label: r.name, icon: 'stats', expandable: false, schema: s, name: r.name, parentName: t, extra: r }));
    }
    case 'parameters': {
      const [s, t] = colsOf();
      return (await q(M.sqlParams(s, t))).map((r) => ({ kind: 'parameter', label: M.paramLabel(r), icon: 'column', expandable: false, schema: s, name: r.name, parentName: t, extra: r }));
    }
    case 'db-triggers':
      return (await q(M.sqlDbTriggers())).map((r) => ({ kind: 'trigger', label: r.name, icon: 'trigger', expandable: false, name: r.name, objectType: 'TR', extra: r, disabled: rowBool(r.is_disabled) }));
    case 'types-system': case 'types-udt': case 'types-table': case 'types-clr': {
      const rows = await q(M.sqlTypes(f.slice(6)));
      return rows.map((r) => ({
        kind: 'type', label: f === 'types-system' ? r.name : M.objectLabel(r), icon: 'type', expandable: false, schema: r.schema, name: r.name,
        objectType: rowBool(r.is_table_type) ? 'TT' : 'TYPE', extra: r, system: f === 'types-system',
      }));
    }
    case 'users':
      return (await q(M.sqlUsers(filter))).map((r) => ({ kind: 'user', label: r.name, icon: 'user', expandable: false, name: r.name, extra: r }));
    case 'db-roles':
      return (await q(M.sqlRoles())).map((r) => ({ kind: 'role', label: r.name, icon: 'role', expandable: false, name: r.name, extra: r, system: rowBool(r.is_fixed_role) || r.name === 'public' }));
    case 'app-roles':
      return (await q(M.sqlAppRoles())).map((r) => ({ kind: 'role', label: r.name, icon: 'role', expandable: false, name: r.name, objectType: 'A', extra: r }));
    case 'schemas':
      return (await q(M.sqlSchemas())).map((r) => ({ kind: 'schema', label: r.name, icon: 'schema', expandable: false, name: r.name, extra: r, system: ['sys', 'INFORMATION_SCHEMA', 'guest'].includes(r.name) || FIXED_ROLE_SCHEMAS.includes(r.name) }));
    case 'logins':
      return (await studio.query(S, M.sqlLogins(filter))).map((r) => ({ kind: 'login', label: r.name, icon: 'login', expandable: false, name: r.name, extra: r, disabled: rowBool(r.is_disabled) }));
    case 'jobs':
      return (await studio.query(S, M.sqlJobs(filter))).map((r) => ({ kind: 'job', label: r.name, icon: rowBool(r.enabled) ? 'job' : 'jobDisabled', expandable: false, name: r.name, extra: r, disabled: !rowBool(r.enabled) }));
    case 'error-logs': {
      let rows;
      try { rows = await studio.query(S, M.sqlErrorLogs()); } catch (e) {
        if (!isPermissionError(e)) throw e;
        return [M.infoNode(logErrorText(e), true)];
      }
      return logFiles(rows).map((x) => ({ kind: 'error-log', label: logFileLabel(x), icon: 'log', expandable: false, name: String(x.archive), extra: x.row, tooltip: x.date }));
    }
    default:
      if (NAME_KIND[f]) {
        return nameDescs(f, await studio.query(S, M.SIMPLE_NAME_SQL[f], DB_SCOPED.has(f) ? opt : {}));
      }
      return [];
  }
}

function dbDesc(r) {
  return {
    kind: 'database', db: r.name, label: M.databaseLabel(r), icon: M.databaseOffline(r) ? 'databaseOff' : 'database',
    expandable: !M.databaseOffline(r), name: r.name, extra: r, system: M.SYSTEM_DBS.includes(String(r.name).toLowerCase()),
  };
}
