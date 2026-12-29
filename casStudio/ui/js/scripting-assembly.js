// Scripts CREATE e DROP de assemblies: leitura do catálogo e geração.
import { studio } from './studio.js';
import { qn, qs, isTrue } from './sql.js';
import { frame } from './scripting-gen.js';

const PERMISSION = { SAFE_ACCESS: 'SAFE', EXTERNAL_ACCESS: 'EXTERNAL_ACCESS', UNSAFE_ACCESS: 'UNSAFE' };

/** Valor binário lido do servidor, conferido antes de entrar no script. */
function binary(value, name) {
  if (!/^0x[0-9a-f]+$/i.test(String(value))) throw new Error(`Não foi possível ler o conteúdo do assembly ${qn(name)}.`);
  return value;
}

async function loadAssembly(server, db, name, columns) {
  const r = await studio.query(server, `SELECT ${columns} FROM sys.assemblies a `
    + `JOIN sys.assembly_files f ON f.assembly_id = a.assembly_id AND f.file_id = 1 WHERE a.name = ${qs(name)}`, { db });
  if (!r.length) throw new Error(`O assembly ${qn(name)} não existe ou o conteúdo dele não está visível.`);
  return r[0];
}

export function assemblyCreateSql(m) {
  const permission = PERMISSION[m.permission_set_desc];
  if (!permission) throw new Error(`Conjunto de permissões desconhecido no assembly ${qn(m.name)}: ${m.permission_set_desc}`);
  const auth = m.owner && m.owner !== 'dbo' ? ` AUTHORIZATION ${qn(m.owner)}` : '';
  return `CREATE ASSEMBLY ${qn(m.name)}${auth}\n\tFROM ${binary(m.content, m.name)}\n\tWITH PERMISSION_SET = ${permission}`;
}

/** action = CREATE | DROP. */
export async function scriptAssembly(server, db, name, action, o) {
  if (action === 'DROP') return frame(o, db, 'SqlAssembly', qn(name), [`DROP ASSEMBLY ${o.checkExists ? 'IF EXISTS ' : ''}${qn(name)}`]);
  const m = await loadAssembly(server, db, name, 'a.name, USER_NAME(a.principal_id) AS owner, a.permission_set_desc, a.is_visible, f.content');
  let sql = assemblyCreateSql(m);
  if (o.checkExists) sql = `IF NOT EXISTS (SELECT * FROM sys.assemblies WHERE name = ${qs(name)})\n${sql}`;
  const hidden = isTrue(m.is_visible) ? null : `ALTER ASSEMBLY ${qn(name)} WITH VISIBILITY = OFF`;
  return frame(o, db, 'SqlAssembly', qn(name), [sql, hidden]);
}
