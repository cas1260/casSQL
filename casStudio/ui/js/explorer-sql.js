// T-SQL gerado pelo Pesquisador de Objetos (puro, sem DOM): DROP, renomear, índices, EXEC, sequência,
// propriedades estendidas, dependências. Todo identificador passa por qn/q2 e todo literal por qs.
import { qn, q2, qs, typeDisplay, sqlLiteral } from './sql.js';

export const KIND_LABEL = {
  server: 'Servidor', database: 'Banco de Dados', table: 'Tabela', view: 'Exibição', column: 'Coluna', key: 'Chave', constraint: 'Restrição',
  index: 'Índice', trigger: 'Gatilho', statistic: 'Estatística', procedure: 'Procedimento Armazenado', function: 'Função', parameter: 'Parâmetro',
  synonym: 'Sinônimo', sequence: 'Sequência', type: 'Tipo', user: 'Usuário', role: 'Função de Banco de Dados', schema: 'Esquema', login: 'Logon',
  'server-role': 'Função de Servidor', credential: 'Credencial', 'linked-server': 'Servidor Vinculado', 'backup-device': 'Dispositivo de Backup',
  job: 'Trabalho', operator: 'Operador', alert: 'Alerta', 'error-log': 'Log de Erros', diagram: 'Diagrama de Banco de Dados', endpoint: 'Ponto de Extremidade',
  assembly: 'Assembly', certificate: 'Certificado', 'asym-key': 'Chave Assimétrica', 'sym-key': 'Chave Simétrica', proxy: 'Proxy', rule: 'Regra', default: 'Padrão',
  'message-type': 'Tipo de Mensagem', contract: 'Contrato', queue: 'Fila', service: 'Serviço',
};

/** Tipo do objeto para scripting.js (inglês, como o SSMS) e código de sys.objects. */
export const SCRIPT_TYPE = {
  table: ['TABLE', 'U'], view: ['VIEW', 'V'], procedure: ['PROCEDURE', 'P'], function: ['FUNCTION', 'FN'], synonym: ['SYNONYM', 'SN'],
  sequence: ['SEQUENCE', 'SO'], type: ['TYPE', 'TT'], trigger: ['TRIGGER', 'TR'], index: ['INDEX', null], key: ['KEY', null],
  constraint: ['CONSTRAINT', null], statistic: ['STATISTIC', null], schema: ['SCHEMA', null], user: ['USER', null], role: ['ROLE', null],
  login: ['LOGIN', null], database: ['DATABASE', null], job: ['JOB', null], column: ['COLUMN', null], 'server-role': ['SERVER ROLE', null],
  credential: ['CREDENTIAL', null], 'linked-server': ['LINKED SERVER', null],
  assembly: ['ASSEMBLY', null], 'message-type': ['MESSAGE TYPE', null], contract: ['CONTRACT', null], queue: ['QUEUE', 'SQ'], service: ['SERVICE', null],
};

export function scriptObj(sel) {
  const [type, code] = SCRIPT_TYPE[sel.kind] || [String(sel.kind).toUpperCase(), null];
  const o = { schema: sel.schema ?? null, name: sel.name, type, objectType: sel.objectType || code, kind: sel.kind };
  if (sel.parentName) o.parent = { schema: sel.schema ?? null, name: sel.parentName };
  return o;
}

const DROP_KW = { table: 'TABLE', view: 'VIEW', procedure: 'PROCEDURE', function: 'FUNCTION', synonym: 'SYNONYM', sequence: 'SEQUENCE', type: 'TYPE' };

/** Instrução que remove o objeto. null = o Pesquisador não sabe (use o módulo responsável). */
export function dropSql(sel) {
  const t = () => q2(sel.schema, sel.parentName);
  switch (sel.kind) {
    case 'table': case 'view': case 'procedure': case 'function': case 'synonym': case 'sequence': case 'type':
      return `DROP ${DROP_KW[sel.kind]} ${q2(sel.schema, sel.name)}`;
    case 'trigger': return sel.parentName ? `DROP TRIGGER ${q2(sel.schema, sel.name)}` : `DROP TRIGGER ${qn(sel.name)} ON DATABASE`;
    case 'index': return `DROP INDEX ${qn(sel.name)} ON ${t()}`;
    case 'key': case 'constraint': return `ALTER TABLE ${t()} DROP CONSTRAINT ${qn(sel.name)}`;
    case 'column': return `ALTER TABLE ${t()} DROP COLUMN ${qn(sel.name)}`;
    case 'statistic': return `DROP STATISTICS ${t()}.${qn(sel.name)}`;
    case 'user': return `DROP USER ${qn(sel.name)}`;
    case 'role': return `DROP ROLE ${qn(sel.name)}`;
    case 'schema': return `DROP SCHEMA ${qn(sel.name)}`;
    case 'assembly': return `DROP ASSEMBLY ${qn(sel.name)}`;
    case 'message-type': return `DROP MESSAGE TYPE ${qn(sel.name)}`;
    case 'contract': return `DROP CONTRACT ${qn(sel.name)}`;
    case 'queue': return `DROP QUEUE ${q2(sel.schema, sel.name)}`;
    case 'service': return `DROP SERVICE ${qn(sel.name)}`;
    case 'login': return `DROP LOGIN ${qn(sel.name)}`;
    case 'database': return `DROP DATABASE ${qn(sel.name)}`;
    case 'credential': return `DROP CREDENTIAL ${qn(sel.name)}`;
    case 'server-role': return `DROP SERVER ROLE ${qn(sel.name)}`;
    case 'backup-device': return `EXEC sp_dropdevice @logicalname = ${qs(sel.name)}`;
    case 'job': return `EXEC msdb.dbo.sp_delete_job @job_name = ${qs(sel.name)}`;
    case 'operator': return `EXEC msdb.dbo.sp_delete_operator @name = ${qs(sel.name)}`;
    case 'alert': return `EXEC msdb.dbo.sp_delete_alert @name = ${qs(sel.name)}`;
    case 'proxy': return `EXEC msdb.dbo.sp_delete_proxy @proxy_name = ${qs(sel.name)}`;
    case 'linked-server': return `EXEC master.dbo.sp_dropserver @server = ${qs(sel.name)}, @droplogins = 'droplogins'`;
    default: return null;
  }
}

// Fora da lista: sinônimo (o SQL Server também não renomeia) e sequência/tipo (sp_rename do casSQL não localiza sequências nem aceita USERDATATYPE, verificado).
export const canRename = (kind) => ['table', 'view', 'procedure', 'function', 'trigger', 'index', 'key', 'constraint',
  'column', 'statistic', 'database', 'user', 'role', 'login', 'job'].includes(kind);

/** Instrução de renomeação. Lança Error se o novo nome for inválido. */
export function renameSql(sel, newName) {
  const nn = String(newName ?? '').trim();
  if (!nn) throw new Error('O nome não pode ficar vazio.');
  if (nn.length > 128) throw new Error('O nome pode ter no máximo 128 caracteres.');
  const full = (...p) => qs(p.map(qn).join('.'));
  switch (sel.kind) {
    case 'table': case 'view': case 'procedure': case 'function': case 'synonym': case 'sequence': case 'trigger': case 'key': case 'constraint':
      return `EXEC sp_rename ${full(sel.schema, sel.name)}, ${qs(nn)}`;
    case 'type': return `EXEC sp_rename ${full(sel.schema, sel.name)}, ${qs(nn)}, N'USERDATATYPE'`;
    case 'column': return `EXEC sp_rename ${full(sel.schema, sel.parentName, sel.name)}, ${qs(nn)}, N'COLUMN'`;
    case 'index': return `EXEC sp_rename ${full(sel.schema, sel.parentName, sel.name)}, ${qs(nn)}, N'INDEX'`;
    case 'statistic': return `EXEC sp_rename ${full(sel.schema, sel.parentName, sel.name)}, ${qs(nn)}, N'STATISTICS'`;
    case 'database': return `ALTER DATABASE ${qn(sel.name)} MODIFY NAME = ${qn(nn)}`;
    case 'user': return `ALTER USER ${qn(sel.name)} WITH NAME = ${qn(nn)}`;
    case 'role': return `ALTER ROLE ${qn(sel.name)} WITH NAME = ${qn(nn)}`;
    case 'login': return `ALTER LOGIN ${qn(sel.name)} WITH NAME = ${qn(nn)}`;
    case 'job': return `EXEC msdb.dbo.sp_update_job @job_name = ${qs(sel.name)}, @new_name = ${qs(nn)}`;
    default: throw new Error('Este tipo de objeto não pode ser renomeado.');
  }
}

/** Nome do nó (rótulo) que a árvore deve mostrar após o rename. */
export const renamedLabel = (sel, nn) => (sel.schema && ['table', 'view', 'procedure', 'function', 'synonym', 'sequence', 'type'].includes(sel.kind) ? `${sel.schema}.${nn}` : nn);

// ---------------------------------------------------------------------------------------------
// Índices
// ---------------------------------------------------------------------------------------------
/** idx = {schema, table, name, clustered, unique, keys:[{name, desc}], included:[name], filter, fillfactor} */
export function createIndexSql(idx) {
  if (!String(idx.name || '').trim()) throw new Error('Informe o nome do índice.');
  if (!idx.keys?.length) throw new Error('Adicione pelo menos uma coluna de chave.');
  const ff = idx.fillfactor === '' || idx.fillfactor == null ? null : Number(idx.fillfactor);
  if (ff != null && (!Number.isInteger(ff) || ff < 1 || ff > 100)) throw new Error('O fator de preenchimento deve ser um inteiro entre 1 e 100.');
  let s = `CREATE ${idx.unique ? 'UNIQUE ' : ''}${idx.clustered ? 'CLUSTERED' : 'NONCLUSTERED'} INDEX ${qn(idx.name.trim())}\n    ON ${q2(idx.schema, idx.table)} (${idx.keys.map((k) => `${qn(k.name)} ${k.desc ? 'DESC' : 'ASC'}`).join(', ')})`;
  if (idx.included?.length) s += `\n    INCLUDE (${idx.included.map(qn).join(', ')})`;
  if (String(idx.filter || '').trim()) s += `\n    WHERE ${idx.filter.trim()}`;
  if (ff != null) s += `\n    WITH (FILLFACTOR = ${ff})`;
  return s;
}

export function alterIndexSql(schema, table, name, action) {
  const a = { rebuild: 'REBUILD', reorganize: 'REORGANIZE', disable: 'DISABLE' }[action];
  if (!a) throw new Error('Ação de índice desconhecida: ' + action);
  return `ALTER INDEX ${name == null ? 'ALL' : qn(name)} ON ${q2(schema, table)} ${a}`;
}
export const updateStatsSql = (schema, table, stat) => `UPDATE STATISTICS ${q2(schema, table)}${stat ? ' ' + qn(stat) : ''}`;
export const queueStateSql = (sel, enable) => `ALTER QUEUE ${q2(sel.schema, sel.name)} WITH STATUS = ${enable ? 'ON' : 'OFF'}`;
export function triggerStateSql(sel, enable) {
  const on = sel.parentName ? q2(sel.schema, sel.parentName) : 'DATABASE';
  return `${enable ? 'ENABLE' : 'DISABLE'} TRIGGER ${sel.parentName ? q2(sel.schema, sel.name) : qn(sel.name)} ON ${on}`;
}

// ---------------------------------------------------------------------------------------------
// Assemblies
// ---------------------------------------------------------------------------------------------
const assemblyContent = (name) => 'FROM sys.assemblies a JOIN sys.assembly_files f ON f.assembly_id = a.assembly_id AND f.file_id = 1 '
  + `WHERE a.name = ${qs(name)}`;
export const assemblyHashSql = (name) => `SELECT HASHBYTES('SHA2_512', f.content) AS hash ${assemblyContent(name)}`;
export const assemblyTrustInfoSql = (name) => 'SELECT h.name, h.hash, CASE WHEN t.hash IS NULL THEN 0 ELSE 1 END AS is_trusted, t.description, t.create_date, t.created_by\n'
  + `FROM (SELECT a.name, HASHBYTES('SHA2_512', f.content) AS hash ${assemblyContent(name)}) h\n`
  + 'LEFT JOIN sys.trusted_assemblies t ON t.hash = h.hash;';

/** Rotinas do assembly e assemblies que o referenciam. O LEFT JOIN em sys.triggers cobre gatilho DDL, que não está em sys.objects. */
export const assemblyDependentsSql = (name) => 'SELECT s.name AS [schema], ISNULL(o.name, t.name) AS name, ISNULL(o.type_desc, t.type_desc) AS type, m.assembly_class, m.assembly_method\n'
  + 'FROM sys.assembly_modules m\n'
  + 'JOIN sys.assemblies a ON a.assembly_id = m.assembly_id\n'
  + 'LEFT JOIN sys.objects o ON o.object_id = m.object_id\n'
  + 'LEFT JOIN sys.schemas s ON s.schema_id = o.schema_id\n'
  + 'LEFT JOIN sys.triggers t ON t.object_id = m.object_id\n'
  + `WHERE a.name = ${qs(name)}\n`
  + 'ORDER BY [schema], name;\n\n'
  + 'SELECT r.name AS referencing_assembly\n'
  + 'FROM sys.assembly_references ar\n'
  + 'JOIN sys.assemblies a ON a.assembly_id = ar.referenced_assembly_id\n'
  + 'JOIN sys.assemblies r ON r.assembly_id = ar.assembly_id\n'
  + `WHERE a.name = ${qs(name)}\n`
  + 'ORDER BY r.name;';

/** Script para confiar no assembly; quem executa é o usuário. */
export function assemblyTrustSql(name, hash) {
  if (!/^0x[0-9a-f]{128}$/i.test(String(hash))) throw new Error(`Não foi possível calcular o hash do assembly ${qn(name)}.`);
  return '-- ATENÇÃO: confiar num assembly permite que o código dele rode no servidor.\n'
    + '-- Execute somente se conhecer a origem e o conteúdo do assembly.\n'
    + `EXEC sys.sp_add_trusted_assembly @hash = ${hash}, @description = ${qs(name)};\n`;
}

// ---------------------------------------------------------------------------------------------
// Livro-Razão
// ---------------------------------------------------------------------------------------------
export const ledgerDigestSql = () => 'EXEC sys.sp_generate_database_ledger_digest;\n';
export const ledgerVerifySql = () => '-- Sem um digest guardado fora do servidor, a verificação não protege contra quem controla o arquivo inteiro.\n'
  + "DECLARE @digests nvarchar(max) = N'cole aqui o digest guardado';\n"
  + 'EXEC sys.sp_verify_database_ledger @digests;\n';

// ---------------------------------------------------------------------------------------------
// Executar Procedimento
// ---------------------------------------------------------------------------------------------
const STRINGY = /^(n?var)?char|^n?text|^xml|^sysname/i;
/** params = [{name:'@id', type:'int', isOutput, isNull, hasDefault, value}] → script como o SSMS. */
export function execProcSql(db, schema, name, params) {
  const out = params.filter((p) => p.isOutput);
  const decl = ['@return_value int', ...out.map((p) => `${p.name} ${p.type}`)];
  const args = [];
  for (const p of params) {
    const empty = p.value == null || String(p.value) === '';
    let v;
    if (p.isNull) v = 'NULL';
    else if (empty && p.hasDefault && !p.isOutput) continue;
    else if (empty) v = STRINGY.test(p.type) ? "N''" : 'NULL';
    else v = sqlLiteral(p.value, p.type);
    args.push(`${p.name} = ${p.isOutput ? (p.name + ' OUTPUT') : v}`);
    if (p.isOutput && v !== 'NULL' && !empty) decl[decl.findIndex((d) => d.startsWith(p.name + ' '))] += ` = ${v}`;
  }
  const L = [];
  if (db) L.push(`USE ${qn(db)}`, 'GO', '');
  L.push(`DECLARE\t${decl.join(',\n\t\t')}`, '');
  L.push(`EXEC\t@return_value = ${q2(schema, name)}${args.length ? '\n\t\t' + args.join(',\n\t\t') : ''}`, '');
  for (const p of out) L.push(`SELECT\t${p.name} as ${qs(p.name)}`);
  L.push("SELECT\t'Return Value' = @return_value", '', 'GO');
  return L.join('\n');
}

// ---------------------------------------------------------------------------------------------
// Sequência
// ---------------------------------------------------------------------------------------------
const INT_RE = /^-?\d+$/;
/** seq = {start?, increment, min, max, cycle, cache} (strings). cache '' = NO CACHE. restart true → RESTART WITH start. */
export function alterSequenceSql(schema, name, seq) {
  const num = (label, v) => { const t = String(v ?? '').trim(); if (!INT_RE.test(t)) throw new Error(`${label} deve ser um número inteiro.`); return t; };
  const parts = [];
  if (seq.restart) parts.push(`RESTART WITH ${num('Valor inicial', seq.start)}`);
  parts.push(`INCREMENT BY ${num('Incremento', seq.increment)}`);
  parts.push(String(seq.min ?? '').trim() === '' ? 'NO MINVALUE' : `MINVALUE ${num('Valor mínimo', seq.min)}`);
  parts.push(String(seq.max ?? '').trim() === '' ? 'NO MAXVALUE' : `MAXVALUE ${num('Valor máximo', seq.max)}`);
  parts.push(seq.cycle ? 'CYCLE' : 'NO CYCLE');
  parts.push(String(seq.cache ?? '').trim() === '' ? 'NO CACHE' : `CACHE ${num('Tamanho do cache', seq.cache)}`);
  return `ALTER SEQUENCE ${q2(schema, name)}\n    ${parts.join('\n    ')}`;
}

// ---------------------------------------------------------------------------------------------
// Propriedades estendidas
// ---------------------------------------------------------------------------------------------
const LEVEL1 = { table: 'TABLE', view: 'VIEW', procedure: 'PROCEDURE', function: 'FUNCTION', synonym: 'SYNONYM', sequence: 'SEQUENCE', type: 'TYPE' };
/** Argumentos @level... de sp_*extendedproperty; '' para o banco. null se o tipo não suporta. */
export function extPropLevels(sel) {
  if (sel.kind === 'database') return '';
  if (sel.kind === 'schema') return `@level0type = N'SCHEMA', @level0name = ${qs(sel.name)}`;
  const l0 = `@level0type = N'SCHEMA', @level0name = ${qs(sel.schema)}`;
  if (LEVEL1[sel.kind]) return `${l0}, @level1type = N'${LEVEL1[sel.kind]}', @level1name = ${qs(sel.name)}`;
  if (sel.kind === 'column') return `${l0}, @level1type = N'TABLE', @level1name = ${qs(sel.parentName)}, @level2type = N'COLUMN', @level2name = ${qs(sel.name)}`;
  return null;
}
export const extPropSupported = (kind) => ['database', 'schema', 'column', ...Object.keys(LEVEL1)].includes(kind);

/** SELECT das propriedades do objeto (a ser executado no banco). */
export function extPropsSql(sel) {
  const base = 'SELECT p.name, CAST(p.value AS nvarchar(max)) AS value FROM sys.extended_properties p WHERE ';
  const oid = (s, n) => `OBJECT_ID(${qs(q2(s, n))})`;
  let w;
  if (sel.kind === 'database') w = 'p.class = 0';
  else if (sel.kind === 'schema') w = `p.class = 3 AND p.major_id = SCHEMA_ID(${qs(sel.name)})`;
  else if (sel.kind === 'column') w = `p.class = 1 AND p.major_id = ${oid(sel.schema, sel.parentName)} AND p.minor_id = (SELECT column_id FROM sys.columns WHERE object_id = ${oid(sel.schema, sel.parentName)} AND name = ${qs(sel.name)})`;
  else if (sel.kind === 'type') w = `p.class = 6 AND p.major_id = (SELECT user_type_id FROM sys.types WHERE schema_id = SCHEMA_ID(${qs(sel.schema)}) AND name = ${qs(sel.name)})`;
  else w = `p.class = 1 AND p.minor_id = 0 AND p.major_id = ${oid(sel.schema, sel.name)}`;
  return `${base}${w} ORDER BY p.name`;
}

/** Diferença entre listas {name,value} → instruções add/update/drop. */
export function extPropsDiff(sel, before, after) {
  const lv = extPropLevels(sel);
  if (lv == null) throw new Error('Este tipo de objeto não suporta propriedades estendidas.');
  const tail = lv ? ', ' + lv : '';
  const old = new Map(before.map((p) => [p.name, p.value]));
  const seen = new Set();
  const out = [];
  for (const p of after) {
    const n = String(p.name ?? '').trim();
    if (!n) continue;
    if (seen.has(n)) throw new Error(`Propriedade duplicada: ${n}`);
    seen.add(n);
    if (!old.has(n)) out.push(`EXEC sp_addextendedproperty @name = ${qs(n)}, @value = ${qs(p.value ?? '')}${tail}`);
    else if ((old.get(n) ?? '') !== (p.value ?? '')) out.push(`EXEC sp_updateextendedproperty @name = ${qs(n)}, @value = ${qs(p.value ?? '')}${tail}`);
  }
  for (const [n] of old) if (!seen.has(n)) out.push(`EXEC sp_dropextendedproperty @name = ${qs(n)}${tail}`);
  return out;
}

// ---------------------------------------------------------------------------------------------
// Dependências
// ---------------------------------------------------------------------------------------------
export function stripComments(sql) {
  return String(sql ?? '').replace(/\/\*[\s\S]*?\*\//g, ' ').replace(/--[^\r\n]*/g, ' ');
}
const esc = (s) => String(s).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
/** O texto cita o objeto? Aceita [esq].[nome], esq.nome ou só o nome (quando o esquema é o padrão do texto). */
export function mentions(text, schema, name) {
  const t = stripComments(text);
  const id = (s) => `(?:\\[${esc(String(s).replace(/]/g, ']]'))}\\]|"${esc(s)}"|${esc(s)})`;
  const nm = id(name);
  const left = '(?<![\\w@#$.\\]"])';
  const right = '(?![\\w$])';
  const qualified = schema ? new RegExp(`${left}${id(schema)}\\s*\\.\\s*${nm}${right}`, 'i') : null;
  if (qualified && qualified.test(t)) return true;
  if (schema && schema.toLowerCase() !== 'dbo') return false;
  return new RegExp(`${left}${nm}${right}`, 'i').test(t);
}

/** objects: [{schema,name,type,definition?}], fks: [{parentSchema,parentName,refSchema,refName,fk}]. */
export function findDependencies(target, objects, fks) {
  const key = (o) => `${o.schema}.${o.name}`.toLowerCase();
  const dependents = new Map();
  const dependsOn = new Map();
  const add = (m, o, reason) => { const k = key(o); if (!m.has(k)) m.set(k, { schema: o.schema, name: o.name, type: o.type, reason }); };
  for (const o of objects) {
    if (key(o) === key(target)) continue;
    if (o.definition && mentions(o.definition, target.schema, target.name)) add(dependents, o, 'Referência no código');
  }
  const self = objects.find((o) => key(o) === key(target));
  if (self?.definition) {
    for (const o of objects) if (key(o) !== key(target) && mentions(self.definition, o.schema, o.name)) add(dependsOn, o, 'Referência no código');
  }
  for (const f of fks || []) {
    const parent = { schema: f.parentSchema, name: f.parentName, type: 'Tabela' };
    const ref = { schema: f.refSchema, name: f.refName, type: 'Tabela' };
    if (key(ref) === key(target) && key(parent) !== key(target)) add(dependents, parent, `Chave estrangeira ${f.fk}`);
    if (key(parent) === key(target) && key(ref) !== key(target)) add(dependsOn, ref, `Chave estrangeira ${f.fk}`);
  }
  const sort = (m) => [...m.values()].sort((a, b) => key(a).localeCompare(key(b)));
  return { dependents: sort(dependents), dependsOn: sort(dependsOn) };
}

export const sqlModulesAll = () => 'SELECT s.name AS [schema], o.name, o.type, m.definition FROM sys.sql_modules m JOIN sys.objects o ON o.object_id = m.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0';
export const sqlTablesAll = () => "SELECT s.name AS [schema], o.name, o.type FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN ('U', 'SN', 'SO') AND o.is_ms_shipped = 0";
export const sqlFkAll = () => 'SELECT f.name AS fk, ps.name AS parentSchema, po.name AS parentName, rs.name AS refSchema, ro.name AS refName FROM sys.foreign_keys f '
  + 'JOIN sys.objects po ON po.object_id = f.parent_object_id JOIN sys.schemas ps ON ps.schema_id = po.schema_id '
  + 'JOIN sys.objects ro ON ro.object_id = f.referenced_object_id JOIN sys.schemas rs ON rs.schema_id = ro.schema_id';

export const TYPE_ICON = { 'Tabela': 'table', 'Exibição': 'view', 'Procedimento Armazenado': 'procedure', 'Função': 'function', 'Gatilho': 'trigger', 'Sinônimo': 'synonym', 'Sequência': 'sequence' };
export const TYPE_CODE_LABEL = { U: 'Tabela', V: 'Exibição', P: 'Procedimento Armazenado', FN: 'Função', IF: 'Função', TF: 'Função', TR: 'Gatilho', SN: 'Sinônimo', SO: 'Sequência' };

/** Texto SQL de tipos (para Colunas de um UDT) – usado por propriedades. */
export const colTypeText = (r) => (r.is_user_defined == 1 || r.is_user_defined === true ? r.type_name : typeDisplay(r.type_name, r.max_length, r.precision, r.scale));
