// Importar Arquivo Simples / Exportar Dados: parser CSV, inferência de tipos, conversão e serialização (sem DOM).
// Dono: agente ADMIN-DB.
import { qn, qs, q2 } from '../sql.js';

/** "decimal(18,2)" → "[decimal](18, 2)" (como o SSMS escreve). */
const bracketType = (t) => t.replace(/^(\w+)(?:\((.*)\))?$/, (_, b, a) => qn(b) + (a ? `(${a.split(',').join(', ')})` : ''));

export const DELIMITERS = [[',', 'Vírgula ( , )'], [';', 'Ponto e vírgula ( ; )'], ['\t', 'Tabulação'], ['|', 'Barra vertical ( | )'], [' ', 'Espaço']];

/** Parser CSV com aspas (delimitador e quebra de linha dentro de aspas, "" como aspas literal). Pula linhas em branco.
 *  → {rows, ragged}: ragged = linhas com número de campos diferente do da primeira. */
export function parseCsv(text, { delimiter = ',', quote = '"', maxRows = Infinity } = {}) {
  const s = text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
  const rows = [];
  const n = s.length;
  const d = delimiter, q = quote;
  let i = 0, row = [], field = '', inQ = false, fieldStart = true, hasData = false;
  const endField = () => { row.push(field); field = ''; fieldStart = true; };
  const endRow = () => {
    endField();
    if (!(row.length === 1 && row[0] === '' && !hasData)) rows.push(row);
    row = []; hasData = false;
  };
  while (i < n && rows.length < maxRows) {
    const c = s[i];
    if (inQ) {
      if (c === q) {
        if (s[i + 1] === q) { field += q; i += 2; continue; }
        inQ = false; i++; continue;
      }
      field += c; i++; continue;
    }
    if (c === q && fieldStart && q) { inQ = true; fieldStart = false; hasData = true; i++; continue; }
    if (c === d) { endField(); hasData = true; i++; continue; }
    if (c === '\r') { endRow(); i += s[i + 1] === '\n' ? 2 : 1; continue; }
    if (c === '\n') { endRow(); i++; continue; }
    field += c; fieldStart = false; hasData = true; i++;
  }
  if (rows.length < maxRows && (field !== '' || row.length || hasData)) endRow();
  const width = rows[0]?.length || 0;
  return { rows, ragged: rows.filter((r) => r.length !== width).length };
}

/** Escolhe o delimitador que dá número de campos mais estável nas primeiras linhas. */
export function detectDelimiter(text, candidates = [',', ';', '\t', '|']) {
  let best = ',', bestScore = -1;
  for (const d of candidates) {
    const { rows } = parseCsv(text, { delimiter: d, maxRows: 40 });
    if (!rows.length) continue;
    const freq = new Map();
    for (const r of rows) freq.set(r.length, (freq.get(r.length) || 0) + 1);
    let mode = 0, modeN = 0;
    for (const [w, c] of freq) if (c > modeN || (c === modeN && w > mode)) { mode = w; modeN = c; }
    if (mode < 2) continue;
    const score = (modeN / rows.length) * 1000 + mode;
    if (score > bestScore) { bestScore = score; best = d; }
  }
  return best;
}

const INT = /^[+-]?(0|[1-9]\d*)$/;
const DEC = /^[+-]?((0|[1-9]\d*)?\.\d+|(0|[1-9]\d*))$/;
const SCI = /^[+-]?(\d+\.?\d*|\.\d+)[eE][+-]?\d+$/;
const DATE = /^(\d{4})-(\d{2})-(\d{2})$/;
const DTIME = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,7}))?)?$/;
const TIME = /^(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,7}))?)?$/;
const GUID = /^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$/;
const INT32 = [-2147483648n, 2147483647n], INT64 = [-9223372036854775808n, 9223372036854775807n];

const validDate = (y, m, d) => { const t = new Date(Date.UTC(y, m - 1, d)); return t.getUTCFullYear() === y && t.getUTCMonth() === m - 1 && t.getUTCDate() === d; };
const isDate = (v) => { const m = DATE.exec(v); return !!m && validDate(+m[1], +m[2], +m[3]); };
const isDateTime = (v) => { const m = DTIME.exec(v); return !!m && validDate(+m[1], +m[2], +m[3]) && +m[4] < 24 && +m[5] < 60 && (m[6] == null || +m[6] < 60); };
const isTime = (v) => { const m = TIME.exec(v); return !!m && +m[1] < 24 && +m[2] < 60 && (m[3] == null || +m[3] < 60); };
const looksTyped = (v) => { const t = v.trim(); return INT.test(t) || DEC.test(t) || SCI.test(t) || isDate(t) || isDateTime(t) || isTime(t); };

/** Primeira linha é cabeçalho? (todas as células não vazias, distintas, não numéricas/datas e curtas) */
export function detectHeader(rows) {
  const r = rows[0];
  if (!r || rows.length < 2) return false;
  if (r.some((c) => c.trim() === '' || c.length > 128 || looksTyped(c))) return false;
  const set = new Set(r.map((c) => c.trim().toLowerCase()));
  return set.size === r.length;
}

/** Nomes das colunas: do cabeçalho (limpos e sem repetição) ou Coluna1..N. */
export function columnNames(rows, hasHeader, width = Math.max(0, ...rows.map((r) => r.length))) {
  const used = new Set(), out = [];
  for (let i = 0; i < width; i++) {
    let name = hasHeader ? String(rows[0]?.[i] ?? '').trim().replace(/[\u0000-\u001f]/g, ' ').slice(0, 120) : '';
    if (!name) name = `Coluna${i + 1}`;
    let u = name, k = 2;
    while (used.has(u.toLowerCase())) u = `${name}_${k++}`;
    used.add(u.toLowerCase());
    out.push(u);
  }
  return out;
}

/** Infere o tipo de uma coluna a partir de todos os valores. → {type, nullable, decimalComma} */
export function inferColumn(values, { delimiter = ',' } = {}) {
  const ne = values.filter((v) => v != null && v !== '');
  const nullable = ne.length < values.length;
  const res = (type, extra = {}) => ({ type, nullable, decimalComma: false, ...extra });
  if (!ne.length) return res('nvarchar(50)');
  const t = ne.map((v) => v.trim());
  const all = (re) => t.every((v) => re.test(v));
  if (all(/^(0|1|true|false)$/i)) return res('bit');
  if (all(INT)) {
    const bs = t.map((v) => BigInt(v));
    const min = bs.reduce((a, b) => (b < a ? b : a)), max = bs.reduce((a, b) => (b > a ? b : a));
    if (min >= INT32[0] && max <= INT32[1]) return res('int');
    if (min >= INT64[0] && max <= INT64[1]) return res('bigint');
    const digits = Math.max(...t.map((v) => v.replace(/^[+-]/, '').length));
    if (digits <= 38) return res(`decimal(${digits},0)`);
  }
  const decimalOf = (list) => {
    let ip = 1, fp = 0;
    for (const v of list) {
      const [a, b = ''] = v.replace(/^[+-]/, '').split('.');
      ip = Math.max(ip, a.length); fp = Math.max(fp, b.length);
    }
    return ip + fp <= 38 ? `decimal(${ip + fp},${fp})` : 'float';
  };
  if (all(DEC)) return res(decimalOf(t));
  if (delimiter !== ',' && t.some((v) => v.includes(',')) && t.every((v) => DEC.test(v.replace(',', '.')) && !v.includes('.'))) return res(decimalOf(t.map((v) => v.replace(',', '.'))), { decimalComma: true });
  if (t.every((v) => SCI.test(v) || DEC.test(v))) return res('float');
  if (all({ test: isDate })) return res('date');
  if (t.every((v) => isDate(v) || isDateTime(v))) {
    const n = Math.max(0, ...t.map((v) => (DTIME.exec(v)?.[7] || '').length));
    return res(`datetime2(${n})`);
  }
  if (all({ test: isTime })) return res(`time(${Math.max(0, ...t.map((v) => (TIME.exec(v)?.[4] || '').length))})`);
  if (all(GUID)) return res('uniqueidentifier');
  const maxLen = Math.max(1, ...ne.map((v) => v.length));
  return res(maxLen > 4000 ? 'nvarchar(max)' : `nvarchar(${maxLen})`);
}

export function inferTypes(rows, width, opts = {}) {
  const cols = [];
  for (let j = 0; j < width; j++) cols.push(inferColumn(rows.map((r) => r[j] ?? ''), opts));
  return cols;
}

// Só tipos conhecidos entram em T-SQL gerado (o tipo é digitado pelo usuário na grade).
const TYPE_RE = /^(bigint|int|smallint|tinyint|bit|decimal|numeric|money|smallmoney|float|real|date|datetime|datetime2|smalldatetime|datetimeoffset|time|char|varchar|nchar|nvarchar|binary|varbinary|uniqueidentifier|xml|text|ntext)(?:\s*\(\s*(\d+|max)(?:\s*,\s*(\d+))?\s*\))?$/i;
export function normalizeType(spec) {
  const m = TYPE_RE.exec(String(spec ?? '').trim());
  if (!m) throw new Error(`Tipo de dados inválido: ${spec}`);
  const base = m[1].toLowerCase();
  if (m[2] == null) return base;
  return `${base}(${String(m[2]).toLowerCase()}${m[3] != null ? ',' + m[3] : ''})`;
}

export const STRING_TYPES = /^(char|varchar|nchar|nvarchar|text|ntext|xml)\b/i;

/** Valida nomes/tipos das colunas; devolve lista de erros (vazia = ok). */
export function validateColumns(cols) {
  const errs = [], seen = new Set();
  if (!cols.length) errs.push('O arquivo não tem colunas.');
  cols.forEach((c, i) => {
    const n = String(c.name ?? '').trim();
    if (!n) errs.push(`Coluna ${i + 1}: informe o nome.`);
    else if (n.length > 128) errs.push(`Coluna ${n}: nome maior que 128 caracteres.`);
    else if (seen.has(n.toLowerCase())) errs.push(`Coluna ${n}: nome repetido.`);
    seen.add(n.toLowerCase());
    try { normalizeType(c.type); } catch (e) { errs.push(`Coluna ${n || i + 1}: ${e.message}`); }
    if (c.pk && c.nullable) errs.push(`Coluna ${n}: chave primária não pode permitir nulos.`);
  });
  return errs;
}

export function createTableSql(schema, table, cols) {
  const lines = cols.map((c) => `\t${qn(c.name.trim())} ${bracketType(normalizeType(c.type))} ${c.pk || !c.nullable ? 'NOT NULL' : 'NULL'}`);
  const pk = cols.filter((c) => c.pk);
  if (pk.length) lines.push(` CONSTRAINT ${qn('PK_' + table)} PRIMARY KEY CLUSTERED (${pk.map((c) => qn(c.name.trim())).join(', ')})`);
  return `CREATE TABLE ${q2(schema, table)}(\n${lines.join(',\n')}\n)`;
}

const RANGE = { tinyint: [0n, 255n], smallint: [-32768n, 32767n], int: INT32, bigint: INT64 };

/** Converte o texto de uma célula em literal T-SQL conforme a coluna. → {ok, literal} | {ok:false, error} */
export function convertValue(raw, col) {
  const type = normalizeType(col.type);
  const base = type.replace(/\(.*$/, '');
  const args = (/\(([^)]*)\)/.exec(type)?.[1] || '').split(',').filter(Boolean);
  const isStr = STRING_TYPES.test(base);
  if (raw == null || raw === '') {
    if (col.nullable) return { ok: true, literal: 'NULL' };
    if (isStr) return { ok: true, literal: "N''" };
    return { ok: false, error: 'valor vazio em coluna que não permite nulos' };
  }
  const fail = (e) => ({ ok: false, error: e });
  if (isStr) {
    const max = args[0] && args[0] !== 'max' ? Number(args[0]) : Infinity;
    if (raw.length > max) return fail(`texto com ${raw.length} caracteres excede ${type}`);
    return { ok: true, literal: qs(raw) };
  }
  let t = raw.trim();
  if (col.decimalComma) t = t.replace(',', '.');
  if (base === 'bit') {
    if (/^(1|true)$/i.test(t)) return { ok: true, literal: '1' };
    if (/^(0|false)$/i.test(t)) return { ok: true, literal: '0' };
    return fail(`"${raw}" não é um valor bit`);
  }
  if (RANGE[base]) {
    if (!INT.test(t)) return fail(`"${raw}" não é um inteiro`);
    const v = BigInt(t);
    if (v < RANGE[base][0] || v > RANGE[base][1]) return fail(`"${raw}" fora do intervalo de ${base}`);
    return { ok: true, literal: String(v) };
  }
  if (base === 'decimal' || base === 'numeric') {
    if (!DEC.test(t)) return fail(`"${raw}" não é um número decimal`);
    const p = Number(args[0] ?? 18), s = Number(args[1] ?? 0);
    const [a, b = ''] = t.replace(/^[+-]/, '').split('.');
    if (b.length > s || (a === '' ? 0 : a.length) > p - s) return fail(`"${raw}" não cabe em ${type}`);
    return { ok: true, literal: t.replace(/^\+/, '') };
  }
  if (['float', 'real', 'money', 'smallmoney'].includes(base)) {
    if (!(DEC.test(t) || SCI.test(t)) || !Number.isFinite(Number(t))) return fail(`"${raw}" não é um número`);
    return { ok: true, literal: t.replace(/^\+/, '') };
  }
  if (base === 'date') return isDate(t) ? { ok: true, literal: qs(t) } : fail(`"${raw}" não é uma data (AAAA-MM-DD)`);
  if (base === 'time') return isTime(t) ? { ok: true, literal: qs(t) } : fail(`"${raw}" não é uma hora (hh:mm:ss)`);
  if (['datetime', 'datetime2', 'smalldatetime', 'datetimeoffset'].includes(base)) {
    return isDateTime(t) || isDate(t) || (base === 'datetimeoffset' && /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?\s*(Z|[+-]\d{2}:\d{2})$/.test(t)) ? { ok: true, literal: qs(t) } : fail(`"${raw}" não é uma data e hora`);
  }
  if (base === 'uniqueidentifier') return GUID.test(t) ? { ok: true, literal: qs(t) } : fail(`"${raw}" não é um uniqueidentifier`);
  if (base === 'binary' || base === 'varbinary') return /^0x[0-9a-fA-F]*$/.test(t) ? { ok: true, literal: t } : fail(`"${raw}" não é binário (0x...)`);
  return { ok: true, literal: qs(raw) };
}

/** Converte todas as linhas; para no limite de erros. → {values:[string[]], errors:[{row, col, message}]} (row 1-based dos dados) */
export function convertRows(rows, cols, { maxErrors = 20 } = {}) {
  const values = [], errors = [];
  for (let i = 0; i < rows.length && errors.length < maxErrors; i++) {
    const out = new Array(cols.length);
    for (let j = 0; j < cols.length; j++) {
      const r = convertValue(rows[i][j] ?? '', cols[j]);
      if (r.ok) out[j] = r.literal;
      else { errors.push({ row: i + 1, col: cols[j].name, message: r.error }); out[j] = 'NULL'; }
    }
    values.push(out);
  }
  return { values, errors };
}

/** INSERT ... VALUES em lotes. literals: [string[]] já convertidos. */
export function insertStatements(schema, table, colNames, literals, batch = 500) {
  const head = `INSERT INTO ${q2(schema, table)} (${colNames.map((c) => qn(c)).join(', ')}) VALUES\n`;
  const out = [];
  for (let i = 0; i < literals.length; i += batch) out.push(head + literals.slice(i, i + batch).map((r) => `(${r.join(', ')})`).join(',\n'));
  return out;
}

// ---------------------------------------------------------------------------------------------
// Exportação
// ---------------------------------------------------------------------------------------------
export function csvField(v, delimiter = ',', quote = '"') {
  if (v == null) return '';
  const s = String(v);
  if (!quote) return s;
  return s === '' ? s : s.includes(delimiter) || s.includes(quote) || /[\r\n]/.test(s) || /^\s|\s$/.test(s) ? quote + s.split(quote).join(quote + quote) + quote : s;
}
export const csvLine = (values, delimiter = ',', quote = '"') => values.map((v) => csvField(v, delimiter, quote)).join(delimiter);
export function csvText(columns, rows, { delimiter = ',', quote = '"', header = true, bom = false, eol = '\r\n' } = {}) {
  const lines = [];
  if (header) lines.push(csvLine(columns.map((c) => c.name), delimiter, quote));
  for (const r of rows) lines.push(csvLine(r, delimiter, quote));
  return (bom ? '\uFEFF' : '') + lines.join(eol) + (lines.length ? eol : '');
}

const NUMERIC_TYPE = /^(tinyint|smallint|int|bigint|decimal|numeric|float|real|money|smallmoney)\b/i;
export function jsonValue(v, type = '') {
  if (v == null) return 'null';
  if (/^bit\b/i.test(type)) return v === '1' || /^true$/i.test(v) ? 'true' : 'false';
  if (NUMERIC_TYPE.test(type) && /^-?\d+(\.\d+)?([eE][+-]?\d+)?$/.test(v)) return v;
  return JSON.stringify(String(v));
}
export function jsonRow(columns, row) {
  return '{' + columns.map((c, i) => JSON.stringify(c.name) + ':' + jsonValue(row[i], c.type)).join(',') + '}';
}
export const jsonText = (columns, rows) => (rows.length ? '[\n  ' + rows.map((r) => jsonRow(columns, r)).join(',\n  ') + '\n]\n' : '[]\n');

/** Nome de arquivo seguro para uma tabela exportada: schema.tabela.ext */
export const exportFileName = (schema, name, ext) => `${schema ? schema + '.' : ''}${name}`.replace(/[\\/:*?"<>|\u0000-\u001f]/g, '_') + '.' + ext;
