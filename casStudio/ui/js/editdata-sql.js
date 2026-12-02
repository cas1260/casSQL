// Edição de dados: T-SQL de UPDATE/INSERT/DELETE a partir da linha original (puro, sem DOM).
// cols = [{name, type, readonly, lob}] ; pk = [nomes] ; row/orig = [string|null] na ordem de cols.
import { qn, q2, sqlLiteral, typeFamily, parseTypeSpec, isLobType } from './sql.js';

/** Colunas que o usuário não edita: identidade, computada, rowversion/timestamp. */
export const isReadOnlyCol = (c) => !!c.identity || !!c.computed || /^(timestamp|rowversion)$/i.test(parseTypeSpec(c.type).name);

/** Tipos longos/binários que a grade mostra truncados e edita em diálogo. */
export const isBigCol = (c) => isLobType(c.type) || ['binary', 'varbinary', 'image'].includes(parseTypeSpec(c.type).name);

/** Valida e normaliza o texto digitado. Retorna {value} ou {error}. "" em coluna não-texto vira erro; NULL explícito é tratado fora. */
export function parseInput(text, col) {
  const t = String(text);
  const fam = typeFamily(col.type);
  const s = t.trim();
  switch (fam) {
    case 'int': if (!/^[-+]?\d+$/.test(s)) return { error: `"${t}" não é um número inteiro válido para ${col.type}.` }; return { value: String(BigInt(s)) };
    case 'decimal': case 'float': if (!/^[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/i.test(s)) return { error: `"${t}" não é um número válido para ${col.type}.` }; return { value: s.replace(/^\+/, '') };
    case 'bit': {
      const l = s.toLowerCase();
      if (['1', 'true', 'verdadeiro', 'sim'].includes(l)) return { value: '1' };
      if (['0', 'false', 'falso', 'não', 'nao'].includes(l)) return { value: '0' };
      return { error: `"${t}" não é um valor bit válido (use 0, 1, true ou false).` };
    }
    case 'guid': if (!/^[0-9a-f]{8}-?([0-9a-f]{4}-?){3}[0-9a-f]{12}$/i.test(s)) return { error: `"${t}" não é um identificador exclusivo válido.` }; return { value: s.toUpperCase() };
    case 'binary': if (!/^0x[0-9a-f]*$/i.test(s)) return { error: 'Valores binários devem ser informados em hexadecimal (0x...).' }; return { value: s };
    case 'datetime': if (s === '') return { error: 'Informe uma data/hora válida.' }; return { value: s };
    default: return { value: t };
  }
}

/** Literal T-SQL de um valor já validado. */
export function literal(value, col) {
  if (value == null) return 'NULL';
  const fam = typeFamily(col.type);
  if (fam === 'bit') return value === '1' ? '1' : '0';
  return sqlLiteral(value, col.type);
}

/** WHERE que identifica a linha original: pela PK ou, sem PK, por todos os valores comparáveis. */
export function whereClause(cols, pk, orig) {
  const use = pk.length ? cols.filter((c) => pk.includes(c.name)) : cols.filter((c) => !c.lob && !isBigCol(c) && !/^(float|real)$/i.test(parseTypeSpec(c.type).name));
  const parts = use.map((c) => {
    const v = orig[cols.indexOf(c)];
    return v == null ? `${qn(c.name)} IS NULL` : `${qn(c.name)} = ${literal(v, c)}`;
  });
  return parts.join(' AND ');
}

/** UPDATE das colunas alteradas. Sem PK usa UPDATE TOP (1) para nunca alterar mais de uma linha duplicada. */
export function updateStatement(schema, name, cols, pk, orig, row) {
  const sets = [];
  cols.forEach((c, i) => { if (!isReadOnlyCol(c) && row[i] !== orig[i]) sets.push(`${qn(c.name)} = ${literal(row[i], c)}`); });
  if (!sets.length) return null;
  const top = pk.length ? '' : 'TOP (1) ';
  return `UPDATE ${top}${q2(schema, name)} SET ${sets.join(', ')} WHERE ${whereClause(cols, pk, orig)}`;
}

export function deleteStatement(schema, name, cols, pk, orig) {
  const top = pk.length ? '' : 'TOP (1) ';
  return `DELETE ${top}FROM ${q2(schema, name)} WHERE ${whereClause(cols, pk, orig)}`;
}

/** INSERT só com as colunas informadas (não nulas na grade ou obrigatórias); o resto fica para os padrões do servidor. */
export function insertStatement(schema, name, cols, row, touched) {
  const use = cols.map((c, i) => ({ c, i })).filter(({ c, i }) => !isReadOnlyCol(c) && touched.has(i));
  if (!use.length) return `INSERT INTO ${q2(schema, name)} DEFAULT VALUES`;
  return `INSERT INTO ${q2(schema, name)} (${use.map(({ c }) => qn(c.name)).join(', ')}) VALUES (${use.map(({ c, i }) => literal(row[i], c)).join(', ')})`;
}

/** SELECT que relê a linha recém-inserida: por SCOPE_IDENTITY() ou pela PK informada. null se não der para identificar. */
export function rereadStatement(schema, name, cols, pk, row) {
  const select = `SELECT ${cols.map((c) => qn(c.name)).join(', ')} FROM ${q2(schema, name)}`;
  const idCol = cols.find((c) => c.identity);
  if (idCol && (pk.length === 0 || (pk.length === 1 && pk[0] === idCol.name))) return `${select} WHERE ${qn(idCol.name)} = SCOPE_IDENTITY()`;
  if (pk.length && pk.every((n) => row[cols.findIndex((c) => c.name === n)] != null)) {
    return `${select} WHERE ${pk.map((n) => { const i = cols.findIndex((c) => c.name === n); return `${qn(n)} = ${literal(row[i], cols[i])}`; }).join(' AND ')}`;
  }
  return null;
}

/** Instrução + contagem de linhas afetadas (lê a última linha do resultado). */
export const withRowCount = (sql) => `${sql}; SELECT @@ROWCOUNT AS n`;

/** Texto que a célula mostra: valores longos truncados. */
export function displayValue(v, max = 300) {
  if (v == null) return 'NULL';
  const s = String(v);
  return s.length > max ? s.slice(0, max) + '…' : s;
}

/** Mensagem do SSMS quando UPDATE/DELETE não afeta exatamente uma linha. */
export function rowCountProblem(n, hasPk, verb = 'atualizar') {
  if (n === 1) return null;
  if (n === 0) return `Nenhuma linha foi ${verb === 'excluir' ? 'excluída' : 'atualizada'}.\n\nA linha pode ter sido alterada ou excluída por outro usuário desde que foi lida. Atualize a grade e tente novamente.`;
  return `A operação afetaria ${n} linhas, mas apenas uma linha pode ser ${verb === 'excluir' ? 'excluída' : 'atualizada'} por vez.${hasPk ? '' : '\n\nA tabela não tem chave primária e há linhas duplicadas.'}`;
}
