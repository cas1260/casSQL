// Utilitários T-SQL compartilhados (citação, tipos, erros). Dono: agente do Pesquisador de Objetos (aditivo).

/** [nome] com ] escapado. */
export const qn = (s) => '[' + String(s).replace(/]/g, ']]') + ']';
/** [schema].[nome] */
export const q2 = (schema, name) => (schema ? qn(schema) + '.' : '') + qn(name);
/** N'texto' com ' escapado; null → NULL. */
export const qs = (s) => (s == null ? 'NULL' : "N'" + String(s).replace(/'/g, "''") + "'");

/** Nome de tipo para exibição: nvarchar(100), varchar(max), decimal(18,2), datetime2(7)... */
export function typeDisplay(type, maxLength, precision, scale) {
  const t = String(type || '').toLowerCase();
  const ml = Number(maxLength);
  if (['varchar', 'char', 'varbinary', 'binary'].includes(t)) return `${t}(${ml === -1 ? 'max' : ml})`;
  if (['nvarchar', 'nchar'].includes(t)) return `${t}(${ml === -1 ? 'max' : ml / 2})`;
  if (['decimal', 'numeric'].includes(t)) return `${t}(${precision},${scale})`;
  if (['datetime2', 'time', 'datetimeoffset'].includes(t)) return `${t}(${scale})`;
  if (t === 'float' && precision && Number(precision) !== 53) return `float(${precision})`;
  return t;
}

/** Literal T-SQL para um valor vindo da grade (string|null) segundo o tipo da coluna. */
export function sqlLiteral(value, type = '') {
  if (value == null) return 'NULL';
  const t = String(type).toLowerCase();
  if (/^(tinyint|smallint|int|bigint|bit|decimal|numeric|float|real|money|smallmoney)/.test(t) && /^-?\d+(\.\d+)?(e[-+]?\d+)?$/i.test(String(value).trim())) return String(value).trim();
  if (/^(varbinary|binary|timestamp|rowversion|image)/.test(t) && /^0x[0-9a-f]*$/i.test(value)) return value;
  if (/^(char|varchar|text)/.test(t)) return "'" + String(value).replace(/'/g, "''") + "'";
  return qs(value);
}

/** Erro de SQL devolvido pelo servidor. response = QueryResponse completo. */
export class SqlError extends Error {
  constructor(message, response = null) {
    super(message);
    this.name = 'SqlError';
    this.response = response;
    this.number = response?.messages?.find((m) => m.kind === 'error')?.number;
  }
}

/** Texto "Msg N, Nível S, Estado X, Linha L" + mensagem, como o SSMS. */
export function formatSqlMessage(m) {
  if (m.kind !== 'error') return m.text;
  const head = `Msg ${m.number}, Nível ${m.severity}, Estado ${m.state}` + (m.proc ? `, Procedimento ${m.proc}` : '') + `, Linha ${m.abs_line ?? m.line ?? 0}`;
  return head + '\n' + m.text;
}

// ---------------------------------------------------------------------------------------------
// Acréscimos do agente SCRIPTING (puros, sem DOM): tokenizador, tipos e utilitários de scripts.
// ---------------------------------------------------------------------------------------------

/** Tokeniza T-SQL o bastante para achar palavras fora de comentários/literais.
 *  Tokens {t, v, i}: t = ws | comment | str | id ([x] ou "x") | word | num | op. */
export function sqlTokens(sql) {
  const s = String(sql ?? ''), n = s.length, out = [];
  let i = 0;
  const push = (t, j) => { out.push({ t, v: s.slice(i, j), i }); i = j; };
  const closer = (from, q) => {
    let j = from;
    for (;;) {
      const k = s.indexOf(q, j);
      if (k < 0) return n;
      if (s[k + 1] === q) { j = k + 2; continue; }
      return k + 1;
    }
  };
  while (i < n) {
    const c = s[i], c2 = s[i + 1];
    if (/\s/.test(c)) { let j = i + 1; while (j < n && /\s/.test(s[j])) j++; push('ws', j); }
    else if (c === '-' && c2 === '-') { const j = s.indexOf('\n', i); push('comment', j < 0 ? n : j); }
    else if (c === '/' && c2 === '*') {
      let depth = 1, j = i + 2;
      while (j < n && depth) {
        if (s[j] === '/' && s[j + 1] === '*') { depth++; j += 2; }
        else if (s[j] === '*' && s[j + 1] === '/') { depth--; j += 2; }
        else j++;
      }
      push('comment', j);
    }
    else if (c === "'") push('str', closer(i + 1, "'"));
    else if ((c === 'N' || c === 'n') && c2 === "'") push('str', closer(i + 2, "'"));
    else if (c === '[') push('id', closer(i + 1, ']'));
    else if (c === '"') push('id', closer(i + 1, '"'));
    else if (/[0-9]/.test(c) || (c === '.' && /[0-9]/.test(c2 || ''))) {
      let j = i + 1;
      if (c === '0' && (c2 === 'x' || c2 === 'X')) { j = i + 2; while (j < n && /[0-9a-fA-F]/.test(s[j])) j++; }
      else {
        while (j < n && /[0-9.]/.test(s[j])) j++;
        if (/[eE]/.test(s[j] || '') && /[-+0-9]/.test(s[j + 1] || '')) { j += 2; while (j < n && /[0-9]/.test(s[j])) j++; }
      }
      push('num', j);
    }
    else if (/[A-Za-z_#@$\u00C0-\uFFFF]/.test(c)) {
      let j = i + 1;
      while (j < n && /[A-Za-z0-9_#@$\u00C0-\uFFFF]/.test(s[j])) j++;
      push('word', j);
    }
    else if (['<>', '>=', '<=', '!=', '!<', '!>', '||'].includes(c + (c2 || ''))) push('op', i + 2);
    else push('op', i + 1);
  }
  return out;
}

/** Nome de um token de identificador ([x], "x" ou palavra) sem aspas. */
export function unquoteId(tok) {
  const v = typeof tok === 'string' ? tok : tok.v;
  if (v[0] === '[') return v.slice(1, v.endsWith(']') ? -1 : undefined).replace(/]]/g, ']');
  if (v[0] === '"') return v.slice(1, v.endsWith('"') ? -1 : undefined).replace(/""/g, '"');
  return v;
}

/** Troca o primeiro CREATE (ou CREATE OR ALTER) fora de comentários por `by` (ALTER ou CREATE OR ALTER). */
export function replaceLeadingCreate(sql, by = 'ALTER') {
  const toks = sqlTokens(sql);
  const sig = toks.filter((t) => t.t !== 'ws' && t.t !== 'comment');
  const first = sig.find((t) => t.t === 'word');
  if (!first || first.v.toUpperCase() !== 'CREATE') return { sql, replaced: false };
  let end = first.i + first.v.length;
  const k = sig.indexOf(first);
  if (sig[k + 1]?.v.toUpperCase() === 'OR' && sig[k + 2]?.v.toUpperCase() === 'ALTER') end = sig[k + 2].i + 5;
  return { sql: sql.slice(0, first.i) + by + sql.slice(end), replaced: true };
}

/** "[dbo].[T]" | "dbo.T" | "T" → {schema, name}. */
export function splitQualified(text) {
  const toks = sqlTokens(text).filter((t) => t.t === 'id' || t.t === 'word' || t.v === '.');
  const parts = []; let cur = null;
  for (const t of toks) {
    if (t.v === '.') { parts.push(cur); cur = null; } else cur = unquoteId(t);
  }
  parts.push(cur);
  const name = parts.pop() ?? '';
  const schema = parts.pop() || null;
  return { schema, name, db: parts.pop() || null };
}

/** "nvarchar(100)" | "decimal(18, 2)" | "[dbo].[tp]" → {name, args:[...], udt}. */
export function parseTypeSpec(spec) {
  const s = String(spec ?? '').trim();
  const m = /^(.*?)\s*(?:\(\s*([^)]*)\))?\s*$/.exec(s) || [];
  const base = (m[1] || s).trim();
  const q = splitQualified(base);
  const args = m[2] != null && m[2] !== '' ? m[2].split(',').map((x) => x.trim().toLowerCase()) : [];
  const udt = !!q.schema || (!!q.name && !isSystemType(q.name));
  return { name: udt ? q.name : q.name.toLowerCase(), schema: q.schema, args, udt };
}

const SYS_TYPES = new Set(['bigint', 'binary', 'bit', 'char', 'date', 'datetime', 'datetime2', 'datetimeoffset', 'decimal', 'float', 'geography', 'geometry', 'hierarchyid', 'image', 'int', 'money', 'nchar', 'ntext', 'numeric', 'nvarchar', 'real', 'smalldatetime', 'smallint', 'smallmoney', 'sql_variant', 'sysname', 'text', 'time', 'timestamp', 'tinyint', 'uniqueidentifier', 'varbinary', 'varchar', 'xml']);
export const isSystemType = (name) => SYS_TYPES.has(String(name).toLowerCase());

/** Texto de tipo normalizado (minúsculas, "max" minúsculo, ", " entre argumentos): "NVARCHAR(MAX)" → "nvarchar(max)". */
export function normalizeTypeSpec(spec) {
  const p = parseTypeSpec(spec);
  if (p.udt) return (p.schema ? p.schema + '.' : '') + p.name + (p.args.length ? `(${p.args.join(', ')})` : '');
  return p.name + (p.args.length ? `(${p.args.join(', ')})` : '');
}

/** Como o SSMS escreve o tipo num script: "nvarchar(100)" → "[nvarchar](100)", "decimal(18,2)" → "[decimal](18, 2)". */
export function bracketType(spec) {
  const p = parseTypeSpec(spec);
  const base = p.udt ? q2(p.schema, p.name) : qn(p.name);
  return base + (p.args.length ? `(${p.args.join(', ')})` : '');
}

/** Família do tipo, para alinhamento/edição: int | decimal | float | string | binary | datetime | bit | guid | xml | variant | other. */
export function typeFamily(spec) {
  const n = parseTypeSpec(spec).name;
  if (['tinyint', 'smallint', 'int', 'bigint'].includes(n)) return 'int';
  if (['decimal', 'numeric', 'money', 'smallmoney'].includes(n)) return 'decimal';
  if (['float', 'real'].includes(n)) return 'float';
  if (['char', 'varchar', 'nchar', 'nvarchar', 'text', 'ntext', 'sysname'].includes(n)) return 'string';
  if (['binary', 'varbinary', 'image', 'timestamp', 'rowversion'].includes(n)) return 'binary';
  if (['date', 'time', 'datetime', 'datetime2', 'smalldatetime', 'datetimeoffset'].includes(n)) return 'datetime';
  if (n === 'bit') return 'bit';
  if (n === 'uniqueidentifier') return 'guid';
  if (n === 'xml') return 'xml';
  if (n === 'sql_variant') return 'variant';
  return 'other';
}

/** Tipos LOB (max/text/image/xml): valores longos, não comparáveis em WHERE de edição. */
export function isLobType(spec) {
  const p = parseTypeSpec(spec);
  return ['text', 'ntext', 'image', 'xml'].includes(p.name) || (['varchar', 'nvarchar', 'varbinary'].includes(p.name) && p.args[0] === 'max');
}

/** Garante exatamente um par de parênteses externos: "x" → "(x)", "(x)" → "(x)", "(a)+(b)" → "((a)+(b))". */
export function wrapParens(expr) {
  const s = String(expr ?? '').trim();
  if (s[0] === '(' && s.endsWith(')')) {
    let depth = 0, ok = true;
    for (const t of sqlTokens(s)) {
      if (t.t !== 'op') continue;
      if (t.v === '(') depth++;
      else if (t.v === ')') { depth--; if (depth === 0 && t.i !== s.length - 1) { ok = false; break; } }
    }
    if (ok) return s;
  }
  return '(' + s + ')';
}

/** 01/12/2026 18:21:41 (data do cabeçalho "Script Date" do SSMS). */
export function scriptDate(d = new Date()) {
  const p = (n, l = 2) => String(n).padStart(l, '0');
  return `${p(d.getDate())}/${p(d.getMonth() + 1)}/${d.getFullYear()} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

/** Parâmetro de modelo do SSMS: <Nome, int,> */
export const templateParam = (name, type = '', value = '') => `<${name},${type ? ' ' + type : ''},${value ? ' ' + value : ''}>`;

/** Booleano vindo da grade ("1"/"0"/true...). */
export const isTrue = (v) => v === true || v === 1 || v === '1' || String(v).toLowerCase() === 'true';
