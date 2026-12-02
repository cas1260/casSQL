// Geração de INSERTs de dados (assistente "Somente dados" / "Esquema e dados"). Puro: recebe colunas e linhas.
import { qn, q2, sqlLiteral } from './sql.js';

/** cols = [{name, type, identity, computed}] ; rows = [[string|null]] (na ordem de cols). Lotes de `size` linhas. */
export function dataBatches(schema, name, cols, rows, size = 100) {
  const use = cols.map((c, i) => ({ ...c, i })).filter((c) => !c.computed && !/^(timestamp|rowversion)$/i.test(c.type));
  if (!use.length || !rows.length) return [];
  const hasIdentity = use.some((c) => c.identity);
  const head = `INSERT ${q2(schema, name)} (${use.map((c) => qn(c.name)).join(', ')}) VALUES `;
  const out = [];
  if (hasIdentity) out.push(`SET IDENTITY_INSERT ${q2(schema, name)} ON`);
  for (let i = 0; i < rows.length; i += size) {
    const chunk = rows.slice(i, i + size).map((r) => '(' + use.map((c) => sqlLiteral(r[c.i], c.type)).join(', ') + ')');
    out.push(head + chunk.join(',\n'));
  }
  if (hasIdentity) out.push(`SET IDENTITY_INSERT ${q2(schema, name)} OFF`);
  return out;
}
