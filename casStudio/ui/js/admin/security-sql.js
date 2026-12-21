// Geração pura de T-SQL das telas de segurança (sem DOM: testável em Node). security.js reexporta tudo.
// "Plano" = lista ordenada de passos {db, sql}; cada passo roda em lote próprio (CREATE SCHEMA exige isso).
import { qn, qs, q2 } from '../sql.js';

export const FIXED_SERVER_ROLES = ['sysadmin', 'securityadmin', 'serveradmin', 'setupadmin', 'processadmin', 'diskadmin', 'dbcreator', 'bulkadmin'];

// Permissões que o casSQL aceita em GRANT (verificado); o SSMS mostra mais, mas o servidor recusaria.
export const SERVER_PERMISSIONS = [
  'ADMINISTER BULK OPERATIONS', 'ALTER ANY CONNECTION', 'ALTER ANY CREDENTIAL', 'ALTER ANY DATABASE', 'ALTER ANY ENDPOINT',
  'ALTER ANY EVENT NOTIFICATION', 'ALTER ANY EVENT SESSION', 'ALTER ANY LINKED SERVER', 'ALTER ANY LOGIN', 'ALTER ANY SERVER AUDIT',
  'ALTER ANY SERVER ROLE', 'ALTER RESOURCES', 'ALTER SERVER STATE', 'ALTER SETTINGS', 'ALTER TRACE', 'AUTHENTICATE SERVER',
  'CONNECT ANY DATABASE', 'CONNECT SQL', 'CONTROL SERVER', 'CREATE ANY DATABASE', 'CREATE DDL EVENT NOTIFICATION', 'CREATE ENDPOINT',
  'CREATE SERVER ROLE', 'CREATE TRACE EVENT NOTIFICATION', 'EXTERNAL ACCESS ASSEMBLY', 'IMPERSONATE ANY LOGIN',
  'SELECT ALL USER SECURABLES', 'SHUTDOWN', 'UNSAFE ASSEMBLY', 'VIEW ANY DATABASE', 'VIEW ANY DEFINITION', 'VIEW SERVER STATE',
];
export const DB_PERMISSIONS = [
  'ALTER', 'ALTER ANY ROLE', 'ALTER ANY SCHEMA', 'ALTER ANY USER', 'BACKUP DATABASE', 'BACKUP LOG', 'CONNECT', 'CONTROL',
  'CREATE DATABASE', 'CREATE FUNCTION', 'CREATE PROCEDURE', 'CREATE ROLE', 'CREATE SCHEMA', 'CREATE TABLE', 'CREATE VIEW',
  'DELETE', 'EXECUTE', 'INSERT', 'REFERENCES', 'SELECT', 'TAKE OWNERSHIP', 'UPDATE', 'VIEW DATABASE STATE', 'VIEW DEFINITION',
];
export const SCHEMA_PERMISSIONS = ['ALTER', 'CONTROL', 'DELETE', 'EXECUTE', 'INSERT', 'REFERENCES', 'SELECT', 'TAKE OWNERSHIP', 'UPDATE', 'VIEW DEFINITION'];

const TBL = ['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'REFERENCES', 'ALTER', 'CONTROL', 'TAKE OWNERSHIP', 'VIEW DEFINITION'];
const COMMON = ['ALTER', 'CONTROL', 'TAKE OWNERSHIP', 'VIEW DEFINITION'];

/** Código de sys.objects.type (U, V, P, FN, IF, TF, SO, SN...) a partir de código ou descrição. */
export function normObjType(t) {
  const x = String(t || '').trim().toUpperCase().replace(/\s+/g, '_');
  const map = {
    TABLE: 'U', USER_TABLE: 'U', VIEW: 'V', PROCEDURE: 'P', STORED_PROCEDURE: 'P', SQL_STORED_PROCEDURE: 'P',
    FUNCTION: 'FN', SCALAR_FUNCTION: 'FN', SQL_SCALAR_FUNCTION: 'FN', SQL_INLINE_TABLE_VALUED_FUNCTION: 'IF',
    SQL_TABLE_VALUED_FUNCTION: 'TF', INLINE_FUNCTION: 'IF', TABLE_FUNCTION: 'TF', SEQUENCE: 'SO', SEQUENCE_OBJECT: 'SO', SYNONYM: 'SN',
  };
  return map[x] || x || 'U';
}

/** Permissões possíveis para um objeto, conforme o tipo (código de sys.objects.type). */
export function objectPermissionList(type) {
  switch (normObjType(type)) {
    case 'P': case 'PC': return ['EXECUTE', ...COMMON];
    case 'FN': case 'FS': case 'AF': return ['EXECUTE', 'REFERENCES', ...COMMON];
    case 'IF': case 'TF': case 'FT': return TBL;
    case 'SO': return ['REFERENCES', 'UPDATE', ...COMMON];
    case 'SN': return ['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'EXECUTE', 'CONTROL', 'TAKE OWNERSHIP', 'VIEW DEFINITION'];
    default: return TBL;
  }
}
/** SELECT/UPDATE/REFERENCES aceitam lista de colunas (tabelas, views e funções de tabela). */
export const COLUMN_PERMISSIONS = ['SELECT', 'UPDATE', 'REFERENCES'];
export const hasColumns = (type) => ['U', 'V', 'IF', 'TF'].includes(normObjType(type));

export const step = (db, sql) => ({ db: db || null, sql });

/** Texto de script: USE/GO quando o banco muda e GO após cada passo. */
export function planScript(plan) {
  const out = [];
  let cur;
  for (const p of plan) {
    if (p.db && p.db !== cur) { out.push(`USE ${qn(p.db)}\nGO`); cur = p.db; }
    out.push(`${p.sql}\nGO`);
  }
  return out.join('\n') + (out.length ? '\n' : '');
}

// ---------------------------------------------------------------------------------------------
// Permissões
// ---------------------------------------------------------------------------------------------
/** target: {kind:'server'|'database'} | {kind:'schema', name} | {kind:'object', schema, name} */
export function onClause(t) {
  if (!t || t.kind === 'server' || t.kind === 'database') return '';
  if (t.kind === 'schema') return ` ON SCHEMA::${qn(t.name)}`;
  return ` ON OBJECT::${q2(t.schema, t.name)}`;
}

export function permSql({ action, perm, target, cols, principal, grantOption, cascade }) {
  const p = perm + (cols && cols.length ? ` (${cols.map(qn).join(', ')})` : '');
  const on = onClause(target);
  if (action === 'GRANT') return `GRANT ${p}${on} TO ${qn(principal)}${grantOption ? ' WITH GRANT OPTION' : ''}`;
  if (action === 'DENY') return `DENY ${p}${on} TO ${qn(principal)}${cascade ? ' CASCADE' : ''}`;
  return `REVOKE ${grantOption ? 'GRANT OPTION FOR ' : ''}${p}${on} FROM ${qn(principal)}${cascade ? ' CASCADE' : ''}`;
}

/** orig/cur: {PERMISSÃO: 'G'|'W'|'D'} (G conceder, W conceder com concessão, D negar; ausente = nada). Só o que mudou. */
export function permDiffSql(target, principal, orig, cur, cols) {
  const out = [];
  const names = [...new Set([...Object.keys(orig || {}), ...Object.keys(cur || {})])].sort();
  for (const perm of names) {
    const a = orig?.[perm] || null, b = cur?.[perm] || null;
    if (a === b) continue;
    const base = { perm, target, cols, principal };
    if (!b) out.push(permSql({ ...base, action: 'REVOKE', cascade: a === 'W' }));
    else if (b === 'D') out.push(permSql({ ...base, action: 'DENY', cascade: a === 'W' }));
    else if (b === 'W') out.push(permSql({ ...base, action: 'GRANT', grantOption: true }));
    // ponytail: REVOKE GRANT OPTION FOR do casSQL apaga a permissão inteira (o SQL Server a mantém como GRANT);
    // REVOKE ... CASCADE + GRANT dá o mesmo resultado nos dois.
    else if (a === 'W') out.push(permSql({ ...base, action: 'REVOKE', cascade: true }), permSql({ ...base, action: 'GRANT' }));
    else out.push(permSql({ ...base, action: 'GRANT' }));
  }
  return out;
}

/** Linhas de sys.*_permissions (permission_name, state) → mapa {PERM: 'G'|'W'|'D'}. */
export function permMap(rows) {
  const m = {};
  for (const r of rows) {
    const s = r.state;
    if (s === 'G' || s === 'W' || s === 'D') m[String(r.permission_name).toUpperCase()] = s;
  }
  return m;
}

// ---------------------------------------------------------------------------------------------
// Membros de funções
// ---------------------------------------------------------------------------------------------
export function memberDiff(orig, cur) {
  const lc = (l) => new Map((l || []).map((x) => [String(x).toLowerCase(), x]));
  const a = lc(orig), b = lc(cur);
  return {
    add: [...b].filter(([k]) => !a.has(k)).map(([, v]) => v).sort(),
    drop: [...a].filter(([k]) => !b.has(k)).map(([, v]) => v).sort(),
  };
}

/** Funções de servidor de um logon (ou funções de servidor dentro de outra). */
export function serverRolesSql(member, orig, cur) {
  const d = memberDiff(orig, cur);
  return [...d.add.map((r) => `ALTER SERVER ROLE ${qn(r)} ADD MEMBER ${qn(member)}`), ...d.drop.map((r) => `ALTER SERVER ROLE ${qn(r)} DROP MEMBER ${qn(member)}`)];
}
/** Funções de banco de um usuário. */
export function dbRolesSql(member, orig, cur) {
  const d = memberDiff(orig, cur);
  return [...d.add.map((r) => `ALTER ROLE ${qn(r)} ADD MEMBER ${qn(member)}`), ...d.drop.map((r) => `ALTER ROLE ${qn(r)} DROP MEMBER ${qn(member)}`)];
}
/** Membros de uma função (visão da função): role fixo, membros adicionados/removidos. */
export function roleMembersSql(kind, role, orig, cur) {
  const d = memberDiff(orig, cur);
  const head = kind === 'server' ? 'ALTER SERVER ROLE' : 'ALTER ROLE';
  return [...d.add.map((m) => `${head} ${qn(role)} ADD MEMBER ${qn(m)}`), ...d.drop.map((m) => `${head} ${qn(role)} DROP MEMBER ${qn(m)}`)];
}

// ---------------------------------------------------------------------------------------------
// Logons
// ---------------------------------------------------------------------------------------------
export function validateLogin(o, isNew) {
  if (!String(o.name || '').trim()) return 'O nome do logon é obrigatório.';
  if (o.windows) return /^[^\\]+\\[^\\]+$/.test(String(o.name).trim()) ? null : 'Informe o logon do Windows como DOMÍNIO\\usuário.';
  if (isNew && !o.password) return 'A senha é obrigatória para um logon do SQL Server.';
  if ((o.password || o.confirm) && o.password !== o.confirm) return 'A senha e a confirmação da senha não coincidem.';
  if (o.mustChange && (!o.checkPolicy || !o.checkExpiration)) return 'Para exigir a troca de senha no próximo logon é preciso impor a política e a expiração de senha.';
  if (o.mustChange && !o.password) return 'A troca obrigatória de senha exige informar uma nova senha.';
  if (o.mustChange && o.oldPassword) return 'Não é possível combinar a senha antiga com a troca obrigatória de senha.';
  if (o.checkExpiration && !o.checkPolicy) return 'Impor a expiração de senha exige impor a política de senha.';
  return null;
}

export function createLoginSql(o) {
  if (o.windows) {
    const opts = [o.defaultDb && `DEFAULT_DATABASE = ${qn(o.defaultDb)}`, o.defaultLang && `DEFAULT_LANGUAGE = ${qn(o.defaultLang)}`].filter(Boolean);
    return `CREATE LOGIN ${qn(o.name)} FROM WINDOWS${opts.length ? ' WITH ' + opts.join(', ') : ''}`;
  }
  const w = [`PASSWORD = ${qs(o.password)}${o.mustChange ? ' MUST_CHANGE' : ''}`];
  if (o.defaultDb) w.push(`DEFAULT_DATABASE = ${qn(o.defaultDb)}`);
  if (o.defaultLang) w.push(`DEFAULT_LANGUAGE = ${qn(o.defaultLang)}`);
  w.push(`CHECK_EXPIRATION = ${o.checkExpiration ? 'ON' : 'OFF'}`, `CHECK_POLICY = ${o.checkPolicy ? 'ON' : 'OFF'}`);
  if (o.credential) w.push(`CREDENTIAL = ${qn(o.credential)}`);
  return `CREATE LOGIN ${qn(o.name)} WITH ${w.join(', ')}`;
}

/** Comandos só do que mudou entre o logon carregado (orig) e o formulário (cur). */
export function alterLoginSql(orig, cur) {
  const out = [];
  const w = [];
  if (cur.password) {
    w.push(`PASSWORD = ${qs(cur.password)}` + (cur.oldPassword ? ` OLD_PASSWORD = ${qs(cur.oldPassword)}` : '')
      + (cur.mustChange ? ' MUST_CHANGE' : '') + (cur.unlock ? ' UNLOCK' : ''));
  } else if (cur.unlock) w.push('UNLOCK');
  if ((cur.defaultDb || '') !== (orig.defaultDb || '') && cur.defaultDb) w.push(`DEFAULT_DATABASE = ${qn(cur.defaultDb)}`);
  if ((cur.defaultLang || '') !== (orig.defaultLang || '') && cur.defaultLang) w.push(`DEFAULT_LANGUAGE = ${qn(cur.defaultLang)}`);
  const pol = cur.checkPolicy !== orig.checkPolicy, exp = cur.checkExpiration !== orig.checkExpiration;
  const polSql = `CHECK_POLICY = ${cur.checkPolicy ? 'ON' : 'OFF'}`, expSql = `CHECK_EXPIRATION = ${cur.checkExpiration ? 'ON' : 'OFF'}`;
  // desligar a política exige desligar a expiração antes; ligar a expiração exige a política antes
  if (cur.checkPolicy) { if (pol) w.push(polSql); if (exp) w.push(expSql); } else { if (exp) w.push(expSql); if (pol) w.push(polSql); }
  if ((cur.credential || '') !== (orig.credential || '')) w.push(cur.credential ? `CREDENTIAL = ${qn(cur.credential)}` : 'NO CREDENTIAL');
  if (w.length) out.push(`ALTER LOGIN ${qn(orig.name)} WITH ${w.join(', ')}`);
  if (!!cur.disabled !== !!orig.disabled) out.push(`ALTER LOGIN ${qn(orig.name)} ${cur.disabled ? 'DISABLE' : 'ENABLE'}`);
  return out;
}

/** Mapeamento de usuário por banco. maps: [{db, mapped, user, schema, origUser, origSchema, roles:{orig,cur}}] */
export function mappingPlan(login, maps) {
  const plan = [];
  for (const m of maps) {
    const was = !!m.origUser, now = !!m.mapped;
    if (!was && !now) continue;
    if (was && !now) { plan.push(step(m.db, `DROP USER ${qn(m.origUser)}`)); continue; }
    let u = m.origUser;
    if (!was) {
      u = m.user || login;
      plan.push(step(m.db, `CREATE USER ${qn(u)} FOR LOGIN ${qn(login)}` + (m.schema ? ` WITH DEFAULT_SCHEMA = ${qn(m.schema)}` : '')));
    } else {
      if (m.user && m.user !== u) { plan.push(step(m.db, `ALTER USER ${qn(u)} WITH NAME = ${qn(m.user)}`)); u = m.user; }
      if (m.schema && m.schema !== (m.origSchema || '')) plan.push(step(m.db, `ALTER USER ${qn(u)} WITH DEFAULT_SCHEMA = ${qn(m.schema)}`));
    }
    for (const s of dbRolesSql(u, m.roles?.orig, m.roles?.cur)) plan.push(step(m.db, s));
  }
  return plan;
}

// ---------------------------------------------------------------------------------------------
// Credenciais, usuários, funções, esquemas
// ---------------------------------------------------------------------------------------------
export function credentialSql(orig, cur) {
  const secret = cur.secret ? `, SECRET = ${qs(cur.secret)}` : '';
  if (!orig) return `CREATE CREDENTIAL ${qn(cur.name)} WITH IDENTITY = ${qs(cur.identity)}${secret}`;
  const w = [];
  if (cur.identity !== orig.identity) w.push(`IDENTITY = ${qs(cur.identity)}`);
  if (cur.secret) w.push(`SECRET = ${qs(cur.secret)}`);
  return w.length ? `ALTER CREDENTIAL ${qn(orig.name)} WITH ${w.join(', ')}` : null;
}

/** type: 'login' | 'nologin' | 'password' */
export function createUserSql(o) {
  const sch = o.schema ? `DEFAULT_SCHEMA = ${qn(o.schema)}` : '';
  if (o.type === 'nologin') return `CREATE USER ${qn(o.name)} WITHOUT LOGIN` + (sch ? ` WITH ${sch}` : '');
  if (o.type === 'password') return `CREATE USER ${qn(o.name)} WITH PASSWORD = ${qs(o.password)}` + (sch ? `, ${sch}` : '');
  return `CREATE USER ${qn(o.name)} FOR LOGIN ${qn(o.login)}` + (sch ? ` WITH ${sch}` : '');
}

export function alterUserSql(orig, cur) {
  const out = [];
  let u = orig.name;
  if (cur.name && cur.name !== u) { out.push(`ALTER USER ${qn(u)} WITH NAME = ${qn(cur.name)}`); u = cur.name; }
  const w = [];
  if (cur.schema && cur.schema !== (orig.schema || '')) w.push(`DEFAULT_SCHEMA = ${qn(cur.schema)}`);
  if (cur.login && cur.login !== (orig.login || '')) w.push(`LOGIN = ${qn(cur.login)}`);
  if (w.length) out.push(`ALTER USER ${qn(u)} WITH ${w.join(', ')}`);
  return { statements: out, name: u };
}

export const createRoleSql = (name, owner) => `CREATE ROLE ${qn(name)}` + (owner ? ` AUTHORIZATION ${qn(owner)}` : '');
export const createServerRoleSql = (name, owner) => `CREATE SERVER ROLE ${qn(name)}` + (owner ? ` AUTHORIZATION ${qn(owner)}` : '');
export const createSchemaSql = (name, owner) => `CREATE SCHEMA ${qn(name)}` + (owner ? ` AUTHORIZATION ${qn(owner)}` : '');
export const authorizeSql = (kind, name, owner) => `ALTER AUTHORIZATION ON ${kind.toUpperCase()}::${qn(name)} TO ${qn(owner)}`;

// ---------------------------------------------------------------------------------------------
// Propriedades estendidas (sp_*extendedproperty)
// ---------------------------------------------------------------------------------------------
/** level: [[tipo, nome], ...] (até 3 níveis), ex.: [['SCHEMA','dbo']]. */
function extArgs(level, name, value) {
  const a = [`@name = ${qs(name)}`];
  if (value !== undefined) a.push(`@value = ${qs(value)}`);
  level.forEach(([t, n], i) => a.push(`@level${i}type = ${qs(t)}`, `@level${i}name = ${qs(n)}`));
  return a.join(', ');
}
export function extPropsSql(level, orig, cur) {
  const out = [];
  const o = new Map((orig || []).map((p) => [p.name, p.value ?? '']));
  const c = new Map((cur || []).filter((p) => String(p.name || '').trim()).map((p) => [p.name, p.value ?? '']));
  for (const [n, v] of c) {
    if (!o.has(n)) out.push(`EXEC sys.sp_addextendedproperty ${extArgs(level, n, v)}`);
    else if (o.get(n) !== v) out.push(`EXEC sys.sp_updateextendedproperty ${extArgs(level, n, v)}`);
  }
  for (const n of o.keys()) if (!c.has(n)) out.push(`EXEC sys.sp_dropextendedproperty ${extArgs(level, n)}`);
  return out;
}
