// Editor T-SQL do casStudio: textarea transparente sobre camada de realce virtualizada, sem bibliotecas.
// Contrato: casStudio/README.md (createEditor, tokenize, splitBatches, formatSql). Dono: agente EDITOR.
// Este módulo NÃO toca o DOM ao carregar (os testes em Node importam as funções puras).
import { studio } from './studio.js';
import { typeDisplay, qn } from './sql.js';

// ui.js usa `document` ao carregar: só no navegador (os testes em Node usam apenas as funções puras).
const UI = typeof document !== 'undefined' ? await import('./ui.js') : null;

// =============================================================================================
// 1. Léxico T-SQL
// =============================================================================================
const words = (s) => new Set(s.trim().split(/\s+/));

const RESERVED_LIST = `ADD ALL ALTER AND ANY AS ASC AUTHORIZATION BACKUP BEGIN BETWEEN BREAK BROWSE BULK BY CASCADE CASE
CHECK CHECKPOINT CLOSE CLUSTERED COLLATE COLUMN COMMIT COMPUTE CONSTRAINT CONTAINS CONTAINSTABLE CONTINUE CREATE CROSS CURRENT
CURSOR DATABASE DBCC DEALLOCATE DECLARE DEFAULT DELETE DENY DESC DISK DISTINCT DISTRIBUTED DOUBLE DROP DUMP ELSE END ERRLVL
ESCAPE EXCEPT EXEC EXECUTE EXISTS EXIT EXTERNAL FETCH FILE FILLFACTOR FOR FOREIGN FREETEXT FREETEXTTABLE FROM FULL FUNCTION
GOTO GRANT GROUP HAVING HOLDLOCK IDENTITY IDENTITY_INSERT IDENTITYCOL IF IN INDEX INNER INSERT INTERSECT INTO IS JOIN KEY KILL
LEFT LIKE LINENO LOAD MERGE NATIONAL NOCHECK NONCLUSTERED NOT NULL OF OFF OFFSETS ON OPEN OPENDATASOURCE OPENQUERY OPENROWSET
OPENXML OPTION OR ORDER OUTER OVER PERCENT PIVOT PLAN PRECISION PRIMARY PRINT PROC PROCEDURE PUBLIC RAISERROR READ READTEXT
RECONFIGURE REFERENCES REPLICATION RESTORE RESTRICT RETURN REVERT REVOKE RIGHT ROLLBACK ROWCOUNT ROWGUIDCOL RULE SAVE SCHEMA
SELECT SET SETUSER SHUTDOWN SOME STATISTICS TABLE TABLESAMPLE TEXTSIZE THEN TO TOP TRAN TRANSACTION TRIGGER TRUNCATE TSEQUAL
UNION UNIQUE UNPIVOT UPDATE UPDATETEXT USE VALUES VARYING VIEW WAITFOR WHEN WHERE WHILE WITH WITHIN WRITETEXT`;
const EXTRA_LIST = `ABSOLUTE ACTION AFTER APPLY ASSEMBLY AT AUTO BEFORE CATCH CHANGE COMMITTED COMPRESSION CONNECT CONTROL COPY_ONLY CYCLE DAYS
DEFERRED DELAY DIFFERENTIAL DISABLE ENABLE ENCRYPTION EXCLUSIVE FAST_FORWARD FIRST FOLLOWING FORCE FORWARD_ONLY GLOBAL INCLUDE
INCREMENT INSTEAD KEEP KEYSET LAST LOCAL LOCK LOGIN MATCHED MAXDOP MAXVALUE MINVALUE MOVE NEXT NO NOCOUNT NOLOCK NORECOVERY
NOWAIT OFFSET ONLINE ONLY OPTIMISTIC OUT OUTPUT OWNER PARTITION PRECEDING PRIOR RANGE READONLY READPAST RECOMPILE RECOVERY
RECURSIVE RELATIVE REPEATABLE RETURNS ROLE ROW ROWLOCK ROWS SCHEMABINDING SCROLL SEQUENCE SERIALIZABLE SERVER SNAPSHOT START
STATIC STOPAT SYNONYM TARGET THROW TIES TRY UNBOUNDED UNCOMMITTED UPDLOCK USING WORK XACT_ABORT`;
/** Palavras reservadas (convertidas em maiúsculas ao digitar com uppercaseKeywords). */
export const RESERVED = words(RESERVED_LIST);
export const KEYWORDS = words(RESERVED_LIST + ' ' + EXTRA_LIST);

export const FUNCTIONS = words(`ABS ACOS APP_NAME ASCII ASIN ATAN ATN2 AVG BASE64_DECODE BASE64_ENCODE BINARY_CHECKSUM CAST CEILING CHAR CHARINDEX CHECKSUM CHECKSUM_AGG
CHOOSE COALESCE COL_LENGTH COL_NAME COLUMNPROPERTY CONCAT CONCAT_WS CONVERT COS COT COUNT COUNT_BIG CUME_DIST DATABASEPROPERTYEX
DATALENGTH DATEADD DATEDIFF DATEDIFF_BIG DATEFROMPARTS DATENAME DATEPART DATETIME2FROMPARTS DATETIMEFROMPARTS
DATETIMEOFFSETFROMPARTS DATE_BUCKET DATETRUNC DAY DB_ID DB_NAME DEGREES DENSE_RANK DIFFERENCE EDIT_DISTANCE EDIT_DISTANCE_SIMILARITY EOMONTH ERROR_LINE ERROR_MESSAGE
ERROR_NUMBER ERROR_PROCEDURE ERROR_SEVERITY ERROR_STATE EXP FILE_ID FILE_NAME FIRST_VALUE FLOOR FORMAT FORMATMESSAGE GENERATE_SERIES
GETANSINULL GETDATE GETUTCDATE GREATEST GROUPING GROUPING_ID HAS_PERMS_BY_NAME HOST_ID HOST_NAME IDENT_CURRENT IDENT_INCR IDENT_SEED
IIF INDEXPROPERTY IS_MEMBER IS_ROLEMEMBER IS_SRVROLEMEMBER ISDATE ISJSON ISNULL ISNUMERIC JARO_WINKLER_DISTANCE JARO_WINKLER_SIMILARITY JSON_ARRAYAGG JSON_MODIFY
JSON_OBJECTAGG JSON_QUERY JSON_VALUE LAG
LAST_VALUE LEAD LEAST LEFT LEN LOG LOG10 LOWER LTRIM MAX MIN MONTH NCHAR NEWID NEWSEQUENTIALID NTILE NULLIF OBJECT_DEFINITION
OBJECT_ID OBJECT_NAME OBJECT_SCHEMA_NAME OBJECTPROPERTY OPENJSON ORIGINAL_LOGIN PARSE PARSENAME PATINDEX PERCENT_RANK
PERCENTILE_CONT PERCENTILE_DISC PI POWER PRODUCT QUOTENAME RADIANS RAND RANK REGEXP_COUNT REGEXP_INSTR REGEXP_LIKE
REGEXP_MATCHES REGEXP_REPLACE REGEXP_SPLIT_TO_TABLE REGEXP_SUBSTR REPLACE REPLICATE REVERSE RIGHT ROUND ROW_NUMBER
ROWCOUNT_BIG RTRIM SCHEMA_ID SCHEMA_NAME SCOPE_IDENTITY SERVERPROPERTY SESSIONPROPERTY SIGN SIN SMALLDATETIMEFROMPARTS SOUNDEX
SPACE SQRT SQUARE STATS_DATE STDEV STDEVP STRING_AGG STRING_ESCAPE STRING_SPLIT STUFF SUBSTRING SUM SUSER_ID SUSER_NAME SUSER_SNAME
SWITCHOFFSET SYSDATETIME SYSDATETIMEOFFSET SYSUTCDATETIME TAN TIMEFROMPARTS TODATETIMEOFFSET TRANSLATE TRIGGER_NESTLEVEL TRIM
TRY_CAST TRY_CONVERT TRY_PARSE TYPE_ID TYPE_NAME TYPEPROPERTY UNICODE UNISTR UPPER USER_ID USER_NAME VAR VARP VECTOR_DISTANCE VECTOR_NORM
VECTOR_NORMALIZE VECTORPROPERTY XACT_STATE YEAR`);

const BARE_FUNCTIONS = words('CURRENT_DATE CURRENT_TIMESTAMP CURRENT_USER SESSION_USER SYSTEM_USER USER');

export const DATATYPES = words(`BIGINT BINARY BIT CHAR DATE DATETIME DATETIME2 DATETIMEOFFSET DECIMAL FLOAT GEOGRAPHY GEOMETRY
HIERARCHYID IMAGE INT MONEY NCHAR NTEXT NUMERIC NVARCHAR REAL ROWVERSION SMALLDATETIME SMALLINT SMALLMONEY SQL_VARIANT SYSNAME
TEXT TIME TIMESTAMP TINYINT UNIQUEIDENTIFIER VARBINARY VARCHAR XML JSON VECTOR`);

const IDENT_RE = /[\p{L}_#][\p{L}\p{N}_@#$]*/uy;
const NUM_RE = /0[xX][0-9a-fA-F]*|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?/y;
const VAR_RE = /@@?[\p{L}\p{N}_@#$]*/uy;
const OP_RE = /<>|<=|>=|!=|!<|!>|\+=|-=|\*=|\/=|%=|&=|\|=|\^=|::|[-+*\/%=<>!&|^~]/y;
const MONEY_RE = /\$\d+(?:\.\d+)?/y;
const SQLCMDVAR_RE = /\$\([\p{L}\p{N}_]+\)/uy;

const sticky = (re, t, i) => { re.lastIndex = i; return re.exec(t); };
const onlyWsBefore = (t, i) => {
  let j = i - 1;
  while (j >= 0 && (t[j] === ' ' || t[j] === '\t')) j--;
  return j < 0 || t[j] === '\n';
};

/** Continua/fecha um comentário de bloco (st>0 = profundidade) ou literal entre aspas (-1 ', -2 [ ], -3 ").
 *  Emite o pedaço [tokStart, fim) e devolve [novo índice, novo estado]. */
function finishSpan(t, i, st, tokStart, emit) {
  const n = t.length;
  if (st > 0) {
    let d = st, j = i;
    while (j < n) {
      if (t[j] === '*' && t[j + 1] === '/') { j += 2; if (--d === 0) break; }
      else if (t[j] === '/' && t[j + 1] === '*') { j += 2; d++; }
      else j++;
    }
    if (j > tokStart) emit('comment', tokStart, j);
    return [j, d];
  }
  const q = st === -1 ? "'" : st === -2 ? ']' : '"';
  const type = st === -1 ? 'string' : 'identifier';
  // [..] e ".." não cruzam linhas (um [ esquecido não pinta o resto do arquivo); '..' pode ser multilinha
  let limit = n;
  if (st !== -1) { const nl = t.indexOf('\n', i); if (nl >= 0) limit = nl; }
  let j = i;
  for (;;) {
    const k = t.indexOf(q, j);
    if (k < 0 || k >= limit) {
      if (st === -1) { if (n > tokStart) emit(type, tokStart, n); return [n, st]; }
      if (limit > tokStart) emit(type, tokStart, limit);
      return [limit, 0];
    }
    if (t[k + 1] === q) { j = k + 2; continue; } // '' ]] "" são escapes
    emit(type, tokStart, k + 1);
    return [k + 1, 0];
  }
}

function classifyWord(word, t, end) {
  const U = word.toUpperCase();
  const fn = FUNCTIONS.has(U);
  if (fn) {
    let j = end;
    while (t[j] === ' ' || t[j] === '\t') j++;
    if (t[j] === '(') return 'function';
  }
  if (KEYWORDS.has(U)) return 'keyword';
  if (DATATYPES.has(U)) return 'datatype';
  if (BARE_FUNCTIONS.has(U)) return 'function';
  if (/^(sp|xp|fn)_/i.test(word)) return 'sysproc';
  return 'identifier';
}

/** Varre `t` a partir do estado `st` (0 normal; >0 comentário de bloco de N níveis; -1 string; -2 [ ]; -3 " ").
 *  emit(tipo, início, fim). Devolve o estado ao final do texto. */
function scan(t, st, emit) {
  const n = t.length;
  let i = 0;
  if (st !== 0) [i, st] = finishSpan(t, 0, st, 0, emit);
  while (i < n) {
    const c = t[i];
    if (c <= ' ' || c === '\u00a0') { i++; continue; }
    const c2 = t[i + 1];
    let m;
    if (c === '-' && c2 === '-') {
      let e = t.indexOf('\n', i);
      if (e < 0) e = n;
      emit('comment', i, e); i = e;
    } else if (c === '/' && c2 === '*') {
      [i, st] = finishSpan(t, i + 2, 1, i, emit);
    } else if (c === "'") {
      [i, st] = finishSpan(t, i + 1, -1, i, emit);
    } else if (c === '[') {
      [i, st] = finishSpan(t, i + 1, -2, i, emit);
    } else if (c === '"') {
      [i, st] = finishSpan(t, i + 1, -3, i, emit);
    } else if (c === '@' && (m = sticky(VAR_RE, t, i))) {
      emit('variable', i, i + m[0].length); i += m[0].length;
    } else if (c === '$' && (m = sticky(SQLCMDVAR_RE, t, i) || sticky(MONEY_RE, t, i))) {
      emit(m[0][1] === '(' ? 'variable' : 'number', i, i + m[0].length); i += m[0].length;
    } else if (c === ':' && c2 !== ':' && /[A-Za-z]/.test(c2 || '') && onlyWsBefore(t, i)) {
      let e = t.indexOf('\n', i);
      if (e < 0) e = n;
      emit('sqlcmd', i, e); i = e;
    } else if ((c >= '0' && c <= '9') || (c === '.' && c2 >= '0' && c2 <= '9' && !/[\w\]"]/.test(t[i - 1] || ''))) {
      m = sticky(NUM_RE, t, i);
      emit('number', i, i + m[0].length); i += m[0].length;
    } else if ((m = sticky(IDENT_RE, t, i))) {
      const w = m[0], e = i + w.length;
      if ((w === 'N' || w === 'n') && t[e] === "'") {
        [i, st] = finishSpan(t, e + 1, -1, i, emit);
      } else {
        let type;
        if (w.length === 2 && (w === 'GO' || w === 'go' || w.toUpperCase() === 'GO') && onlyWsBefore(t, i)) {
          let le = t.indexOf('\n', e);
          if (le < 0) le = n;
          if (/^[ \t]*(\d+)?[ \t]*(--.*)?\r?$/.test(t.slice(e, le))) type = 'batch';
        }
        emit(type || classifyWord(w, t, e), i, e);
        i = e;
      }
    } else if ((m = sticky(OP_RE, t, i))) {
      emit('operator', i, i + m[0].length); i += m[0].length;
    } else {
      emit(c === '(' || c === ')' || c === ',' || c === ';' || c === '.' ? 'punct' : 'other', i, i + 1); i++;
    }
  }
  return st;
}

/** Tokens do texto inteiro (sem espaços em branco). type: keyword, function, datatype, sysproc, variable, string,
 *  number, comment, identifier (comum ou [..]/".."), operator, punct, batch (GO em linha própria), sqlcmd, other. */
export function tokenize(sql) {
  const t = String(sql ?? '');
  const out = [];
  scan(t, 0, (type, s, e) => out.push({ type, text: t.slice(s, e), start: s }));
  return out;
}

/** Uso interno do editor: tokens de UMA linha a partir de um estado → {toks:[[ini,fim,tipo]], end}. */
function scanLine(line, st) {
  const toks = [];
  const end = scan(line, st, (type, s, e) => toks.push([s, e, type]));
  return { toks, end };
}

const countNl = (t, a, b) => {
  let n = 0, k = t.indexOf('\n', a);
  while (k >= 0 && k < b) { n++; k = t.indexOf('\n', k + 1); }
  return n;
};

/** Divide em lotes por `GO [n]` em linha própria (fora de strings/comentários). Lotes só com espaços são omitidos.
 *  → [{text, startLine (1-based da 1ª linha de text), repeat}] */
export function splitBatches(sql) {
  const t = String(sql ?? '');
  const out = [];
  let from = 0, fromLine = 1;
  const push = (to, repeat) => {
    const seg = t.slice(from, to);
    if (seg.trim()) out.push({ text: seg, startLine: fromLine, repeat });
  };
  for (const tk of tokenize(t)) {
    if (tk.type !== 'batch') continue;
    const ls = t.lastIndexOf('\n', tk.start - 1) + 1;
    let le = t.indexOf('\n', tk.start);
    if (le < 0) le = t.length;
    const m = /^[ \t]*(\d+)/.exec(t.slice(tk.start + 2, le));
    push(ls, m ? Math.max(1, +m[1]) : 1);
    const next = le < t.length ? le + 1 : le;
    fromLine += countNl(t, from, next);
    from = next;
  }
  push(t.length, 1);
  return out;
}

// =============================================================================================
// 2. Formatação (Formatar Seleção)
// =============================================================================================
const CLAUSE_START = new Set(['FROM', 'WHERE', 'HAVING', 'UNION', 'INTERSECT', 'EXCEPT', 'GROUP', 'ORDER']);
const JOIN_WORDS = new Set(['INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS', 'OUTER', 'JOIN']);
const JOIN_MOD = new Set(['INNER', 'LEFT', 'RIGHT', 'FULL', 'CROSS', 'OUTER']);
const SET_OPS = new Set(['UNION', 'ALL', 'INTERSECT', 'EXCEPT']);
const NO_BREAK_AFTER = new Set(['DELETE', 'NEXT', 'PRIOR', 'FIRST', 'LAST', 'WITHIN', 'BULK']);

/** Quebra antes de FROM/WHERE/JOIN/GROUP BY/ORDER BY/HAVING/UNION e de AND/OR em WHERE/ON/HAVING, palavras-chave em
 *  maiúsculas, vírgula seguida de espaço. Preserva quebras de linha existentes, comentários e literais. Idempotente. */
export function formatSql(sql, opts = {}) {
  const unit = opts.indent ?? '    ';
  const src = String(sql ?? '').replace(/\r\n?/g, '\n');
  const toks = tokenize(src);
  if (!toks.length) return src;
  const lead = src.slice(0, toks[0].start);
  const base = lead.slice(lead.lastIndexOf('\n') + 1);
  const stack = [{ clause: '', between: false, cases: 0, sub: true }];
  let out = lead.replace(/[ \t]+\n/g, '\n');
  let prevU = '', prevText = '', prevEnd = toks[0].start;
  toks.forEach((t, k) => {
    const gap = src.slice(prevEnd, t.start);
    const nl = (gap.match(/\n/g) || []).length;
    const top = stack[stack.length - 1];
    const U = t.type === 'keyword' || t.type === 'batch' ? t.text.toUpperCase() : '';
    let brk = false, extra = '';
    if (U && top.sub && k > 0) {
      if (CLAUSE_START.has(U) && !NO_BREAK_AFTER.has(prevU)) brk = true;
      else if (JOIN_WORDS.has(U) && !JOIN_MOD.has(prevU)) brk = true;
      else if (U === 'SELECT' && SET_OPS.has(prevU)) brk = true;
      else if ((U === 'AND' || U === 'OR') && ['WHERE', 'HAVING', 'ON'].includes(top.clause) && !top.cases && !(U === 'AND' && top.between)) { brk = true; extra = unit; }
    }
    if (k === 0) { /* o espaço inicial já foi copiado */ }
    else if (t.type === 'batch') out += nl >= 2 ? '\n\n' : '\n';
    else if (brk) out += (nl >= 2 ? '\n\n' : '\n') + base + unit.repeat(stack.length - 1) + extra;
    else if (nl > 0) out += (nl >= 2 ? '\n\n' : '\n') + gap.slice(gap.lastIndexOf('\n') + 1);
    else if (t.text === ',' || t.text === ';') out += '';
    else if (gap || prevText === ',') out += ' ';
    out += U ? U : t.text;
    if (U) {
      if (U === 'GO' && t.type === 'batch') { stack.length = 1; top.clause = ''; }
      else if (U === 'JOIN') top.clause = 'JOIN';
      else if (U === 'ON') top.clause = 'ON';
      else if (U === 'WHEN' && !top.cases) top.clause = 'WHEN';
      else if (['SELECT', 'FROM', 'WHERE', 'HAVING', 'GROUP', 'ORDER', 'SET', 'VALUES', 'UNION', 'INTERSECT', 'EXCEPT'].includes(U)) top.clause = U;
      if (U === 'BETWEEN') top.between = true;
      else if (U === 'AND' && top.between) top.between = false;
      else if (U === 'CASE') top.cases++;
      else if (U === 'END' && top.cases > 0) top.cases--;
    }
    if (t.text === '(' && t.type === 'punct') {
      const nx = toks[k + 1];
      stack.push({ clause: '', between: false, cases: 0, sub: !!nx && nx.type === 'keyword' && /^(SELECT|WITH)$/i.test(nx.text) });
    } else if (t.text === ')' && t.type === 'punct' && stack.length > 1) stack.pop();
    else if (t.text === ';' && t.type === 'punct') { top.clause = ''; top.between = false; top.cases = 0; }
    prevU = U; prevText = t.text; prevEnd = t.start + t.text.length;
  });
  return out + (src.slice(prevEnd).includes('\n') ? '\n' : '');
}

// =============================================================================================
// 3. IntelliSense — partes puras (aliases, contexto, filtro, assinaturas)
// =============================================================================================
/** Remove [..] / ".." de um identificador. */
export function unquoteIdent(s) {
  const m = /^\[(.*)\]$/s.exec(s);
  if (m) return m[1].replace(/]]/g, ']');
  const d = /^"(.*)"$/s.exec(s);
  return d ? d[1].replace(/""/g, '"') : s;
}

const isName = (t) => t && (t.type === 'identifier' || t.type === 'sysproc');
const isP = (t, c) => t && t.type === 'punct' && t.text === c;

/** Índice do ')' que fecha o '(' em toks[i] (ou o fim). */
function matchParen(toks, i) {
  let d = 0;
  for (let j = i; j < toks.length; j++) {
    if (isP(toks[j], '(')) d++;
    else if (isP(toks[j], ')') && --d === 0) return j;
  }
  return toks.length - 1;
}

/** Nomes das colunas de saída de uma lista SELECT que começa em toks[i] (logo após SELECT) até FROM/')' no nível 0. */
function selectListColumns(toks, i, end) {
  const cols = [];
  let j = i;
  while (j < end && toks[j].type === 'keyword' && /^(DISTINCT|ALL)$/i.test(toks[j].text)) j++;
  if (j < end && toks[j].type === 'keyword' && /^TOP$/i.test(toks[j].text)) {
    j++;
    if (isP(toks[j], '(')) j = matchParen(toks, j) + 1; else j++;
    if (toks[j] && /^PERCENT$/i.test(toks[j].text)) j++;
    if (toks[j] && /^WITH$/i.test(toks[j].text)) j += 2;
  }
  let item = [], depth = 0;
  const flush = () => {
    const n = item.length, last = item[n - 1];
    if (n >= 3 && item[1].text === '=' && isName(item[0])) cols.push(unquoteIdent(item[0].text));
    else if (isName(last) || (last && last.type === 'function' && n > 1)) {
      const prev = item[n - 2];
      if (n === 1 || (prev && (/^AS$/i.test(prev.text) || prev.text === '.' || prev.text === ')' || isName(prev) || prev.type === 'string' || prev.type === 'number'))) cols.push(unquoteIdent(last.text));
    }
    item = [];
  };
  for (; j < end; j++) {
    const t = toks[j];
    if (t.type === 'punct' && t.text === '(') depth++;
    else if (t.type === 'punct' && t.text === ')') { if (depth === 0) break; depth--; }
    if (depth === 0 && t.type === 'keyword' && /^(FROM|INTO|WHERE|ORDER|GROUP|HAVING|UNION|FOR)$/i.test(t.text)) break;
    if (depth === 0 && isP(t, ',')) { flush(); continue; }
    item.push(t);
  }
  flush();
  return cols;
}

const CLAUSE_WORDS = /^(WHERE|JOIN|INNER|LEFT|RIGHT|FULL|CROSS|OUTER|ON|GROUP|ORDER|HAVING|UNION|SET|SELECT|FROM|WITH|OPTION|VALUES|AS|FOR)$/i;

/** Fontes de dados do texto (um comando/lote): [{alias, db, schema, name, derived, cols}]. `sql` deve conter só o
 *  comando atual. Reconhece FROM/JOIN/UPDATE/INTO/USING, listas com vírgula, AS, dicas WITH(..), funções de tabela,
 *  subconsultas derivadas e CTEs. */
export function parseSources(sql) {
  const toks = tokenize(sql).filter((t) => t.type !== 'comment');
  const out = [];
  const keyword = (t, re) => t && t.type === 'keyword' && re.test(t.text);
  const aliasAt = (j) => {
    if (keyword(toks[j], /^AS$/i)) j++;
    return isName(toks[j]) ? [unquoteIdent(toks[j].text), j + 1] : [null, j];
  };
  const source = (j) => {
    const t = toks[j];
    if (!t) return j;
    if (isP(t, '(')) {
      const close = matchParen(toks, j);
      const inner = toks[j + 1];
      const [alias, nj] = aliasAt(close + 1);
      const cols = keyword(inner, /^SELECT$/i) ? selectListColumns(toks, j + 2, close) : [];
      if (alias) out.push({ alias, derived: true, cols, pos: t.start });
      return nj;
    }
    if (!isName(t)) return j;
    const at = t.start;
    const parts = [unquoteIdent(t.text)];
    j++;
    while (isP(toks[j], '.') && (isName(toks[j + 1]) || (toks[j + 1]?.type === 'keyword' && !CLAUSE_WORDS.test(toks[j + 1].text)))) { parts.push(unquoteIdent(toks[j + 1].text)); j += 2; }
    if (isP(toks[j], '.')) return j; // nome qualificado incompleto (\"dbo.\" sendo digitado): ainda não é uma fonte
    if (isP(toks[j], '(')) j = matchParen(toks, j) + 1;
    if (keyword(toks[j], /^WITH$/i) && isP(toks[j + 1], '(')) j = matchParen(toks, j + 1) + 1;
    const [alias, nj] = aliasAt(j);
    const name = parts[parts.length - 1], schema = parts[parts.length - 2], db = parts[parts.length - 3];
    out.push({ alias: alias || name, db, schema, name, derived: false, cols: [], pos: at });
    return nj;
  };
  let depth = 0, fromDepth = -1; // fromDepth: profundidade de parênteses em que uma lista FROM a, b está aberta
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (isP(t, '(')) depth++;
    else if (isP(t, ')')) { if (depth === fromDepth) fromDepth = -1; depth--; }
    else if (isP(t, ',') && fromDepth === depth) { source(i + 1); continue; }
    if (t.type !== 'keyword') continue;
    if (/^(WHERE|GROUP|ORDER|HAVING|UNION|INTERSECT|EXCEPT|SELECT|SET|VALUES|OPTION|FOR)$/i.test(t.text) && depth === fromDepth) fromDepth = -1;
    if (/^(FROM|JOIN|UPDATE|INTO|USING)$/i.test(t.text)) {
      source(i + 1);
      if (/^FROM$/i.test(t.text)) fromDepth = depth;
    } else if (/^WITH$/i.test(t.text) && isName(toks[i + 1]) && !keyword(toks[i - 1], /^(OPTION|CONTAINS)$/i)) {
      let j = i + 1;
      for (;;) {
        const name = unquoteIdent(toks[j].text);
        let cols = null;
        j++;
        if (isP(toks[j], '(')) { const c = matchParen(toks, j); cols = toks.slice(j + 1, c).filter((x) => isName(x)).map((x) => unquoteIdent(x.text)); j = c + 1; }
        if (!keyword(toks[j], /^AS$/i) || !isP(toks[j + 1], '(')) break;
        const close = matchParen(toks, j + 1);
        const body = keyword(toks[j + 2], /^SELECT$/i) ? selectListColumns(toks, j + 3, close) : [];
        out.push({ alias: name, derived: true, cte: true, cols: cols || body, pos: toks[i + 1].start });
        j = close + 1;
        if (isP(toks[j], ',') && isName(toks[j + 1])) j++; else break;
      }
    }
  }
  return out;
}

/** Limites [início, fim) do comando em `pos`: dentro do lote (GO) e entre `;`. */
export function statementRange(sql, pos) {
  const t = String(sql);
  let start = 0, end = t.length;
  for (const tk of tokenize(t)) {
    const e = tk.start + tk.text.length;
    const sep = tk.type === 'batch' || (tk.type === 'punct' && tk.text === ';');
    if (!sep) continue;
    if (e <= pos) start = tk.type === 'batch' ? t.indexOf('\n', tk.start) + 1 || t.length : e;
    else { end = tk.start; break; }
  }
  return [start, Math.max(start, end)];
}

/** Variáveis declaradas no texto (DECLARE @a int, @b ...; parâmetros de CREATE PROC) → [{name, type}]. */
export function declaredVariables(sql) {
  const toks = tokenize(sql).filter((t) => t.type !== 'comment');
  const seen = new Map();
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.type !== 'variable' || !t.text.startsWith('@') || t.text.startsWith('@@')) continue;
    const nx = toks[i + 1];
    const isDecl = /^AS$/i.test(nx?.text || '') ? toks[i + 2] : nx;
    const ty = isDecl && (isDecl.type === 'datatype' || (isDecl.type === 'identifier' && /^(DECLARE|,)$/i.test(toks[i - 1]?.text || '') ))
      ? isDecl : null;
    const key = t.text.toLowerCase();
    if (ty && !(seen.get(key)?.type)) {
      let text = ty.text;
      if (isP(toks[i + (nx === isDecl ? 2 : 3)], '(')) {
        const o = i + (nx === isDecl ? 2 : 3), c = matchParen(toks, o);
        text += '(' + toks.slice(o + 1, c).map((x) => x.text).join('') + ')';
      }
      seen.set(key, { name: t.text, type: text });
    } else if (!seen.has(key)) seen.set(key, { name: t.text, type: '' });
  }
  return [...seen.values()];
}

const PREV_OBJECT_KW = /^(FROM|JOIN|INTO|UPDATE|EXEC|EXECUTE|TABLE|PROC|PROCEDURE|VIEW|FUNCTION|TRIGGER|USING|MERGE|TRUNCATE|SYNONYM|SEQUENCE)$/i;

/** Contexto de conclusão em `pos`. Devolve null dentro de string/comentário.
 *  → {kind:'member'|'variable'|'object'|'database'|'general', prefix, qualifier:[partes sem aspas], start (onde começa o
 *     trecho a substituir), end, quoted} */
export function completionContext(sql, pos) {
  const t = String(sql);
  for (const tk of tokenize(t)) {
    if (tk.start >= pos) break;
    const e = tk.start + tk.text.length;
    if ((tk.type === 'string' && (pos < e || !/'$/.test(tk.text) || tk.text.length === 1)) || (tk.type === 'comment' && (pos < e || tk.text.startsWith('/*') && !tk.text.endsWith('*/') || tk.text.startsWith('--')))) return null;
  }
  const W = /[\p{L}\p{N}_@#$]/u;
  let s = pos;
  while (s > 0 && W.test(t[s - 1])) s--;
  let quoted = false, start = s;
  if (t[s - 1] === '[') { quoted = true; start = s - 1; }
  else if (t[s - 1] === '"') { quoted = true; start = s - 1; }
  const prefix = t.slice(s, pos);
  const qualifier = [];
  let q = start;
  while (t[q - 1] === '.') {
    let e = q - 1;
    if (t[e - 1] === ']') {
      let b = t.lastIndexOf('[', e - 1);
      while (b > 0 && t[b - 1] === '[') b--; // [a]]b] aproximado
      if (b < 0) break;
      qualifier.unshift(unquoteIdent(t.slice(b, e)));
      q = b;
    } else {
      let b = e;
      while (b > 0 && W.test(t[b - 1])) b--;
      if (b === e) { qualifier.unshift(''); q = e; continue; } // "db..objeto": parte do esquema vazia
      qualifier.unshift(t.slice(b, e));
      q = b;
    }
  }
  if (!qualifier.length && prefix.startsWith('@')) return { kind: 'variable', prefix, qualifier, start: s, end: pos, quoted: false };
  // o que vem antes do nome (qualificado ou não) decide o filtro de objetos
  const [a] = statementRange(t, pos);
  const chain = qualifier.length ? q : start;
  const toks = tokenize(t.slice(a, chain)).filter((x) => x.type !== 'comment');
  const last = toks[toks.length - 1];
  let kind = 'general', objKind = 'any';
  if (last) {
    if (last.type === 'keyword' && /^USE$/i.test(last.text)) kind = 'database';
    else if (last.type === 'keyword' && PREV_OBJECT_KW.test(last.text)) {
      kind = 'object';
      objKind = /^(EXEC|EXECUTE|PROC|PROCEDURE)$/i.test(last.text) ? 'proc' : /^(FROM|JOIN|INTO|UPDATE|TABLE|USING|MERGE|TRUNCATE)$/i.test(last.text) ? 'source' : 'any';
    } else if (isP(last, ',')) {
      let depth = 0;
      for (let i = toks.length - 2; i >= 0; i--) {
        const x = toks[i];
        if (isP(x, ')')) depth++;
        else if (isP(x, '(')) { if (depth === 0) break; depth--; }
        else if (depth === 0 && x.type === 'keyword' && /^(SELECT|WHERE|ON|SET|GROUP|ORDER|HAVING|VALUES|BY)$/i.test(x.text)) break;
        else if (depth === 0 && x.type === 'keyword' && /^FROM$/i.test(x.text)) { kind = 'object'; objKind = 'source'; break; }
      }
    }
  }
  if (qualifier.length) return { kind: 'member', prefix, qualifier, start, end: pos, quoted, objKind: kind === 'object' ? objKind : 'expr', chainStart: q };
  return { kind, prefix, qualifier, start: s, end: pos, quoted: false, objKind, chainStart: start };
}

/** Pontuação de `name` para `prefix` (menor = melhor; null = não casa): 0 prefixo, 1 início de palavra/contém, 2 subsequência. */
export function matchScore(name, prefix) {
  if (!prefix) return 0;
  const n = name.toLowerCase(), p = prefix.toLowerCase();
  if (n.startsWith(p)) return 0 + (n.length === p.length ? -0.5 : 0);
  const k = n.indexOf(p);
  if (k > 0) return /[_ .$#]/.test(n[k - 1]) ? 1 : 1.5;
  let j = 0;
  for (let i = 0; i < n.length && j < p.length; i++) if (n[i] === p[j]) j++;
  return j === p.length ? 2 : null;
}

const cmpLabel = (a, b) => { const x = a.toLowerCase(), y = b.toLowerCase(); return x < y ? -1 : x > y ? 1 : 0; };

/** Filtra e ordena itens {label, sortRank?, ...}: melhor casamento, depois sortRank, depois ordem alfabética. `limit` itens. */
export function filterCompletions(items, prefix, limit = 400) {
  const scored = [];
  items.forEach((it, i) => {
    const s = matchScore(it.label, prefix);
    if (s != null) scored.push([s, it.sortRank ?? 0, i, it]);
  });
  scored.sort((a, b) => a[0] - b[0] || a[1] - b[1] || cmpLabel(a[3].label, b[3].label) || a[2] - b[2]);
  return scored.slice(0, limit).map((x) => x[3]);
}

/** Resolve o qualificador de `alias.` contra as fontes do comando.
 *  → {kind:'source', source} | {kind:'name', parts} (esquema/banco/tabela por nome) */
export function resolveQualifier(qualifier, sources, caret = 0) {
  if (qualifier.length === 1) {
    const q = qualifier[0].toLowerCase();
    const near = (list) => list.reduce((b, s) => (!b || Math.abs((s.pos ?? 0) - caret) < Math.abs((b.pos ?? 0) - caret) ? s : b), null);
    const byAlias = sources.filter((s) => s.alias.toLowerCase() === q);
    const hit = byAlias.find((s) => s.derived) || near(byAlias) || near(sources.filter((s) => !s.derived && s.name.toLowerCase() === q));
    if (hit) return { kind: 'source', source: hit };
  }
  return { kind: 'name', parts: qualifier };
}

/** Função em cujos parênteses (ou EXEC sem parênteses) está `pos` → {parts, arg, exec} ou null. */
export function signatureAt(sql, pos) {
  const [a] = statementRange(sql, pos);
  const toks = tokenize(String(sql).slice(a, pos));
  if (toks.some((t) => t.type === 'string' && !/'$/.test(t.text))) return null;
  const nameBefore = (idx) => {
    const parts = [];
    let j = idx;
    while (j >= 0 && (isName(toks[j]) || toks[j].type === 'function' || toks[j].type === 'datatype' || toks[j].type === 'keyword' && parts.length)) {
      parts.unshift(unquoteIdent(toks[j].text));
      if (toks[j - 1] && toks[j - 1].text === '.') j -= 2; else { j--; break; }
    }
    return parts.length ? parts : null;
  };
  const stack = [];
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (isP(t, '(')) stack.push({ parts: nameBefore(i - 1), arg: 0 });
    else if (isP(t, ')')) stack.pop();
    else if (isP(t, ',') && stack.length) stack[stack.length - 1].arg++;
  }
  for (let k = stack.length - 1; k >= 0; k--) if (stack[k].parts) return { parts: stack[k].parts, arg: stack[k].arg, exec: false };
  if (stack.length) return null;
  for (let i = toks.length - 1; i >= 0; i--) {
    const t = toks[i];
    if (t.type === 'keyword' && /^(EXEC|EXECUTE)$/i.test(t.text)) {
      const parts = [];
      let j = i + 1;
      while (isName(toks[j])) { parts.push(unquoteIdent(toks[j].text)); if (toks[j + 1]?.text === '.') j += 2; else { j++; break; } }
      if (!parts.length || j >= toks.length) return null;
      return { parts, arg: toks.slice(j).filter((x) => isP(x, ',')).length, exec: true };
    }
    if (t.type === 'keyword' && /^(SELECT|FROM|WHERE|SET|INSERT|UPDATE)$/i.test(t.text)) return null;
  }
  return null;
}

/** Assinaturas de funções internas comuns (Informações de Parâmetro). */
export const BUILTIN_SIGNATURES = {
  CAST: 'CAST(expressão AS tipo)', CONVERT: 'CONVERT(tipo, expressão [, estilo])', TRY_CAST: 'TRY_CAST(expressão AS tipo)',
  TRY_CONVERT: 'TRY_CONVERT(tipo, expressão [, estilo])', ISNULL: 'ISNULL(verificar, substituto)', COALESCE: 'COALESCE(expr1, expr2 [, ...])',
  NULLIF: 'NULLIF(expr1, expr2)', IIF: 'IIF(condição, se_verdadeiro, se_falso)', CHOOSE: 'CHOOSE(índice, val1, val2 [, ...])',
  DATEADD: 'DATEADD(parte, número, data)', DATEDIFF: 'DATEDIFF(parte, início, fim)', DATEPART: 'DATEPART(parte, data)',
  DATENAME: 'DATENAME(parte, data)', EOMONTH: 'EOMONTH(data [, meses])', DATEFROMPARTS: 'DATEFROMPARTS(ano, mês, dia)',
  FORMAT: 'FORMAT(valor, formato [, cultura])', SUBSTRING: 'SUBSTRING(expressão, início [, tamanho])', CHARINDEX: 'CHARINDEX(procurar, em [, início])',
  PATINDEX: 'PATINDEX(%padrão%, expressão)', REPLACE: 'REPLACE(texto, procurar, substituir)', STUFF: 'STUFF(texto, início, tamanho, inserir)',
  LEFT: 'LEFT(texto, n)', RIGHT: 'RIGHT(texto, n)', LEN: 'LEN(texto)', LTRIM: 'LTRIM(texto)', RTRIM: 'RTRIM(texto)', TRIM: 'TRIM([caracteres FROM] texto)',
  UPPER: 'UPPER(texto)', LOWER: 'LOWER(texto)', REPLICATE: 'REPLICATE(texto, vezes)', CONCAT: 'CONCAT(val1, val2 [, ...])',
  CONCAT_WS: 'CONCAT_WS(separador, val1, val2 [, ...])', STRING_AGG: 'STRING_AGG(expressão, separador) [WITHIN GROUP (ORDER BY ...)]',
  STRING_SPLIT: 'STRING_SPLIT(texto, separador [, enable_ordinal])', ROUND: 'ROUND(número, casas [, truncar])', POWER: 'POWER(base, expoente)',
  ROW_NUMBER: 'ROW_NUMBER() OVER ([PARTITION BY ...] ORDER BY ...)', RANK: 'RANK() OVER ([PARTITION BY ...] ORDER BY ...)',
  DENSE_RANK: 'DENSE_RANK() OVER ([PARTITION BY ...] ORDER BY ...)', NTILE: 'NTILE(n) OVER ([PARTITION BY ...] ORDER BY ...)',
  LAG: 'LAG(expressão [, deslocamento [, padrão]]) OVER (...)', LEAD: 'LEAD(expressão [, deslocamento [, padrão]]) OVER (...)',
  JSON_VALUE: 'JSON_VALUE(json, caminho)', JSON_QUERY: 'JSON_QUERY(json, caminho)', OPENJSON: 'OPENJSON(json [, caminho]) [WITH (...)]',
  OBJECT_ID: "OBJECT_ID('[esquema.]objeto' [, 'tipo'])", OBJECT_NAME: 'OBJECT_NAME(id [, id_banco])', DB_NAME: 'DB_NAME([id_banco])',
  SERVERPROPERTY: 'SERVERPROPERTY(propriedade)', QUOTENAME: 'QUOTENAME(texto [, delimitador])', PARSENAME: 'PARSENAME(objeto, parte)',
  RAISERROR: 'RAISERROR(mensagem, severidade, estado [, args])', THROW: 'THROW [número, mensagem, estado]', SUM: 'SUM([ALL|DISTINCT] expressão)',
  COUNT: 'COUNT({* | [ALL|DISTINCT] expressão})', AVG: 'AVG([ALL|DISTINCT] expressão)', MIN: 'MIN(expressão)', MAX: 'MAX(expressão)',
  GETDATE: 'GETDATE()', NEWID: 'NEWID()', ABS: 'ABS(número)', CEILING: 'CEILING(número)', FLOOR: 'FLOOR(número)',
  SWITCHOFFSET: 'SWITCHOFFSET(datetimeoffset, fuso)', TODATETIMEOFFSET: 'TODATETIMEOFFSET(data, fuso)', ISNUMERIC: 'ISNUMERIC(expressão)',
  ISDATE: 'ISDATE(expressão)', UNICODE: 'UNICODE(texto)', ASCII: 'ASCII(texto)', CHAR: 'CHAR(código)', NCHAR: 'NCHAR(código)',
  TRANSLATE: 'TRANSLATE(texto, caracteres, tradução)', GENERATE_SERIES: 'GENERATE_SERIES(início, fim [, passo])',
  BASE64_DECODE: 'BASE64_DECODE(texto)', BASE64_ENCODE: 'BASE64_ENCODE(binário [, url_safe])',
  EDIT_DISTANCE: 'EDIT_DISTANCE(texto1, texto2 [, distância_máxima])', EDIT_DISTANCE_SIMILARITY: 'EDIT_DISTANCE_SIMILARITY(texto1, texto2)',
  JARO_WINKLER_DISTANCE: 'JARO_WINKLER_DISTANCE(texto1, texto2)', JARO_WINKLER_SIMILARITY: 'JARO_WINKLER_SIMILARITY(texto1, texto2)',
  JSON_ARRAYAGG: 'JSON_ARRAYAGG(valor [ORDER BY ...] [NULL|ABSENT ON NULL] [RETURNING json])',
  JSON_OBJECTAGG: 'JSON_OBJECTAGG(chave : valor [NULL|ABSENT ON NULL] [RETURNING json])',
  PRODUCT: 'PRODUCT([ALL|DISTINCT] expressão)',
  REGEXP_COUNT: 'REGEXP_COUNT(texto, padrão [, início [, flags]])',
  REGEXP_INSTR: 'REGEXP_INSTR(texto, padrão [, início [, ocorrência [, opção_retorno [, flags [, grupo]]]]])',
  REGEXP_LIKE: 'REGEXP_LIKE(texto, padrão [, flags])', REGEXP_MATCHES: 'REGEXP_MATCHES(texto, padrão [, flags])',
  REGEXP_REPLACE: 'REGEXP_REPLACE(texto, padrão [, substituto [, início [, ocorrência [, flags]]]])',
  REGEXP_SPLIT_TO_TABLE: 'REGEXP_SPLIT_TO_TABLE(texto, padrão [, flags])',
  REGEXP_SUBSTR: 'REGEXP_SUBSTR(texto, padrão [, início [, ocorrência [, flags [, grupo]]]])',
  UNISTR: "UNISTR(texto [, 'caractere_escape'])", VECTOR_DISTANCE: 'VECTOR_DISTANCE(métrica, vetor1, vetor2)',
  VECTOR_NORM: 'VECTOR_NORM(vetor, tipo_norma)', VECTOR_NORMALIZE: 'VECTOR_NORMALIZE(vetor, tipo_norma)',
  VECTORPROPERTY: 'VECTORPROPERTY(vetor, propriedade)',
};

/** Divide "NOME(a, b)" em {before, params:[...]} para destacar o argumento atual. */
export function splitSignature(sig) {
  const o = sig.indexOf('(');
  if (o < 0) return { head: sig, params: [], tail: '' };
  let depth = 0, c = -1;
  for (let i = o; i < sig.length; i++) { if (sig[i] === '(') depth++; else if (sig[i] === ')' && --depth === 0) { c = i; break; } }
  if (c < 0) c = sig.length;
  const inner = sig.slice(o + 1, c);
  const params = [];
  let d = 0, cur = '';
  for (const ch of inner) {
    if ((ch === '[' || ch === '(') ) d++;
    if ((ch === ']' || ch === ')') ) d--;
    if (ch === ',' && d === 0) { params.push(cur.trim()); cur = ''; } else cur += ch;
  }
  if (cur.trim() || params.length) params.push(cur.trim());
  return { head: sig.slice(0, o), params, tail: sig.slice(c) };
}

/** Trechos de código (Inserir Trecho...). `$0` marca onde fica o cursor. */
export const SNIPPETS = [
  ['select', 'SELECT', 'SELECT $0\nFROM '],
  ['insert', 'INSERT', 'INSERT INTO $0 ()\nVALUES ()'],
  ['update', 'UPDATE', 'UPDATE $0\nSET \nWHERE '],
  ['delete', 'DELETE', 'DELETE FROM $0\nWHERE '],
  ['begin tran', 'BEGIN TRAN', 'BEGIN TRANSACTION;\n\n$0\n\nCOMMIT TRANSACTION;'],
  ['try catch', 'TRY CATCH', 'BEGIN TRY\n    $0\nEND TRY\nBEGIN CATCH\n    SELECT ERROR_NUMBER() AS ErrorNumber, ERROR_MESSAGE() AS ErrorMessage;\nEND CATCH'],
  ['cursor', 'CURSOR', 'DECLARE @id INT;\n\nDECLARE cur CURSOR FAST_FORWARD FOR\n    SELECT $0\n    FROM ;\n\nOPEN cur;\nFETCH NEXT FROM cur INTO @id;\nWHILE @@FETCH_STATUS = 0\nBEGIN\n    \n    FETCH NEXT FROM cur INTO @id;\nEND\nCLOSE cur;\nDEALLOCATE cur;'],
  ['while', 'WHILE', 'WHILE $0\nBEGIN\n    \nEND'],
  ['if', 'IF', 'IF $0\nBEGIN\n    \nEND\nELSE\nBEGIN\n    \nEND'],
  ['create procedure', 'CREATE PROCEDURE', 'CREATE PROCEDURE dbo.$0\n    @param1 INT = 0\nAS\nBEGIN\n    SET NOCOUNT ON;\n\n    \nEND'],
  ['create function', 'CREATE FUNCTION', 'CREATE FUNCTION dbo.$0 (@param1 INT)\nRETURNS INT\nAS\nBEGIN\n    RETURN @param1;\nEND'],
  ['create table', 'CREATE TABLE', 'CREATE TABLE dbo.$0\n(\n    Id INT IDENTITY(1,1) NOT NULL PRIMARY KEY,\n    Name NVARCHAR(100) NOT NULL\n);'],
  ['create index', 'CREATE INDEX', 'CREATE NONCLUSTERED INDEX IX_$0\nON dbo.Tabela (Coluna);'],
  ['create view', 'CREATE VIEW', 'CREATE VIEW dbo.$0\nAS\nSELECT \nFROM ;'],
];

/** Envolver com... Cada item recebe o texto selecionado já com recuo aplicado pelo editor. */
export const WRAPPERS = [
  ['BEGIN / END', (s, u) => `BEGIN\n${indentLines(s, u)}\nEND`],
  ['IF', (s, u) => `IF \nBEGIN\n${indentLines(s, u)}\nEND`],
  ['WHILE', (s, u) => `WHILE \nBEGIN\n${indentLines(s, u)}\nEND`],
  ['TRY / CATCH', (s, u) => `BEGIN TRY\n${indentLines(s, u)}\nEND TRY\nBEGIN CATCH\n${u}SELECT ERROR_NUMBER() AS ErrorNumber, ERROR_MESSAGE() AS ErrorMessage;\nEND CATCH`],
  ['Transação', (s, u) => `BEGIN TRANSACTION;\n\n${indentLines(s, '')}\n\nCOMMIT TRANSACTION;`],
];
export function indentLines(text, unit) { return text.split('\n').map((l) => (l ? unit + l : l)).join('\n'); }

// =============================================================================================
// 4. Localizar/Substituir e utilitários de texto (puros)
// =============================================================================================
const WORD_CLASS = '[\\w\\u00C0-\\u024F]';

/** Monta a RegExp de busca. → {re, error}. Sem texto: {re:null}. */
export function buildFindRegex(text, { matchCase = false, wholeWord = false, regex = false } = {}) {
  if (!text) return { re: null, error: null };
  let src = regex ? text : text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  if (wholeWord) src = `(?<!${WORD_CLASS})(?:${src})(?!${WORD_CLASS})`;
  try { return { re: new RegExp(src, 'gm' + (matchCase ? '' : 'i')), error: null }; } catch (e) { return { re: null, error: e.message }; }
}

/** Todas as ocorrências em [from,to] → [{s, e, m}] (m = resultado do exec). Ocorrências vazias só com `empty:true`. */
export function findAll(value, re, { from = 0, to = value.length, limit = 20000, empty = false } = {}) {
  const out = [];
  if (!re) return out;
  const r = new RegExp(re.source, re.flags);
  r.lastIndex = from;
  let m;
  while (out.length < limit && r.lastIndex <= to && (m = r.exec(value))) {
    const s = m.index, e = s + m[0].length;
    if (e > to) break;
    if (e === s) r.lastIndex = e + 1;
    if (e > s || empty) out.push({ s, e, m });
  }
  return out;
}

/** Expande $1, $&, $$, $<nome> e \n \t \\ do texto de substituição (modo regex). */
export function expandReplacement(m, repl) {
  return repl.replace(/\\([nt\\])|\$(?:(\$)|(&)|(\d{1,2})|<(\w+)>)/g, (all, esc, dol, amp, num, name) => {
    if (esc) return esc === 'n' ? '\n' : esc === 't' ? '\t' : '\\';
    if (dol) return '$';
    if (amp) return m[0];
    if (num) { const k = +num; return k < m.length ? (m[k] ?? '') : all; }
    if (name) return m.groups?.[name] ?? '';
    return all;
  });
}

/** Substitui todas as ocorrências em [from,to] → {text: novo texto do trecho, count}. */
export function replaceAllIn(value, re, repl, { regex = false, from = 0, to = value.length } = {}) {
  const hits = findAll(value, re, { from, to, empty: true });
  let out = '', last = from;
  for (const h of hits) {
    out += value.slice(last, h.s) + (regex ? expandReplacement(h.m, repl) : repl);
    last = h.e;
  }
  return { text: out + value.slice(last, to), count: hits.length };
}

/** Linha (0-based) que contém o deslocamento `off`, dado o vetor de inícios de linha. */
export function lineOfOffset(starts, off) {
  let lo = 0, hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid] <= off) lo = mid; else hi = mid - 1;
  }
  return lo;
}

/** Coluna visual (0-based) do caractere `col` com tabulações expandidas. */
export function visualColumn(line, col, tab = 4) {
  let v = 0;
  for (let i = 0; i < col && i < line.length; i++) v += line[i] === '\t' ? tab - (v % tab) : 1;
  return v;
}

/** Região alterada entre `a` (antes) e `b` (depois) por prefixo/sufixo comuns. `hint` limita o prefixo (posição do
 *  cursor antes da edição) para que "aa" + "a" seja inserido onde o usuário digitou. → {pos, del, ins} */
export function diffRange(a, b, hint = Infinity) {
  const n = Math.min(a.length, b.length);
  let p = 0;
  while (p < n && p < hint && a.charCodeAt(p) === b.charCodeAt(p)) p++;
  let s = 0;
  while (s < n - p && a.charCodeAt(a.length - 1 - s) === b.charCodeAt(b.length - 1 - s)) s++;
  return { pos: p, del: a.slice(p, a.length - s), ins: b.slice(p, b.length - s) };
}

/** Comenta/descomenta linhas com `--`. → texto novo ou null se nada mudou. Descomenta se TODAS as linhas não vazias já têm `--`. */
export function toggleLineComments(text, mode) {
  const lines = text.split('\n');
  const body = lines.filter((l) => l.trim());
  if (!body.length) return text;
  const all = body.every((l) => /^\s*--/.test(l));
  const doComment = mode === 'comment' || (mode === 'toggle' && !all);
  if (mode === 'uncomment' || (mode === 'toggle' && all)) {
    return lines.map((l) => l.replace(/^(\s*)-- ?/, '$1')).join('\n');
  }
  if (!doComment) return text;
  const ind = Math.min(...body.map((l) => /^\s*/.exec(l)[0].length));
  return lines.map((l) => (l.trim() ? l.slice(0, ind) + '-- ' + l.slice(ind) : l)).join('\n');
}

/** Recua/desrecua linhas (unit = '\t' ou N espaços). */
export function shiftLines(text, unit, dir, tabSize = 4) {
  const lines = text.split('\n');
  if (dir > 0) return lines.map((l) => (l.trim() ? unit + l : l)).join('\n');
  return lines.map((l) => {
    if (l[0] === '\t') return l.slice(1);
    const m = /^ +/.exec(l);
    return m ? l.slice(Math.min(m[0].length, tabSize)) : l;
  }).join('\n');
}

// =============================================================================================
// 5. IntelliSense — cache de metadados (puro: recebe `run(sql, db) → Promise<object[]>`)
// =============================================================================================
const OBJ_TYPES = "'U','V','P','FN','IF','TF','FS','FT','PC','SN','SO'";
const SYSTEM_SCHEMAS = new Set(['sys', 'information_schema']);
const qualPrefix = (db) => (db ? qn(db) + '.' : '');
const objWhere = (schema, name) => `o.name = ${sqlStr(name)}` + (schema ? ` AND s.name = ${sqlStr(schema)}` : '');
const sqlStr = (s) => "N'" + String(s).replace(/'/g, "''") + "'";

export class SchemaCache {
  constructor(run) {
    this.run = run;
    this.maps = { dbs: null, objs: new Map(), cols: new Map(), params: new Map() };
  }
  clear() { this.maps = { dbs: null, objs: new Map(), cols: new Map(), params: new Map() }; }
  _memo(map, key, fn) {
    if (!map.has(key)) {
      const p = fn().catch((e) => { map.delete(key); throw e; });
      p.then((v) => { p.value = v; }, () => {});
      map.set(key, p);
    }
    return map.get(key);
  }
  databases() {
    const m = this.maps;
    if (!m.dbs) {
      m.dbs = this.run('SELECT name FROM sys.databases ORDER BY name', '').then((r) => r.map((x) => x.name), (e) => { m.dbs = null; throw e; });
      m.dbs.then((v) => { m.dbs.value = v; }, () => {});
    }
    return m.dbs;
  }
  /** → {schemas:[nome], objects:[{schema,name,type,system}]}; db vazio = banco atual. */
  objects(db = '') {
    return this._memo(this.maps.objs, db.toLowerCase(), async () => {
      const pre = qualPrefix(db);
      const [sch, obj] = await Promise.all([
        this.run(`SELECT name FROM ${pre}sys.schemas ORDER BY name`),
        this.run(`SELECT TOP 20000 s.name AS sch, o.name AS nm, o.type AS ty FROM ${pre}sys.all_objects o JOIN ${pre}sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN (${OBJ_TYPES}) ORDER BY s.name, o.name`),
      ]);
      return {
        schemas: sch.map((r) => r.name),
        objects: obj.map((r) => ({ schema: r.sch, name: r.nm, type: String(r.ty).trim(), system: SYSTEM_SCHEMAS.has(String(r.sch).toLowerCase()) })),
      };
    });
  }
  peekObjects(db = '') { return this.maps.objs.get(db.toLowerCase())?.value || null; }
  peekDatabases() { return this.maps.dbs?.value || null; }
  _key(db, schema, name) { return [db, schema, name].join('\u0001').toLowerCase(); }
  /** → [{name, type, nullable, identity}] */
  columns(db, schema, name) {
    return this._memo(this.maps.cols, this._key(db, schema, name), async () => {
      const pre = qualPrefix(db);
      const sel = (ident) => `SELECT c.name AS nm, t.name AS ty, c.max_length AS ml, c.precision AS pr, c.scale AS sc, c.is_nullable AS nl, ${ident} AS idn FROM ${pre}sys.columns c JOIN ${pre}sys.types t ON t.user_type_id = c.user_type_id JOIN ${pre}sys.all_objects o ON o.object_id = c.object_id JOIN ${pre}sys.schemas s ON s.schema_id = o.schema_id WHERE ${objWhere(schema, name)} ORDER BY c.column_id`;
      let rows;
      try { rows = await this.run(sel('c.is_identity')); } catch { rows = await this.run(sel('0')); }
      return rows.map((r) => ({ name: r.nm, type: typeDisplay(r.ty, r.ml, r.pr, r.sc), nullable: r.nl === '1' || r.nl === 1 || r.nl === 'true', identity: r.idn === '1' || r.idn === 1 || r.idn === 'true' }));
    });
  }
  peekColumns(db, schema, name) { return this.maps.cols.get(this._key(db, schema, name))?.value || null; }
  /** → [{name, type, output, id}] (id 0 = retorno de função) */
  parameters(db, schema, name) {
    return this._memo(this.maps.params, this._key(db, schema, name), async () => {
      const pre = qualPrefix(db);
      const rows = await this.run(`SELECT p.name AS nm, t.name AS ty, p.max_length AS ml, p.precision AS pr, p.scale AS sc, p.is_output AS ou, p.parameter_id AS id FROM ${pre}sys.parameters p JOIN ${pre}sys.types t ON t.user_type_id = p.user_type_id JOIN ${pre}sys.all_objects o ON o.object_id = p.object_id JOIN ${pre}sys.schemas s ON s.schema_id = o.schema_id WHERE ${objWhere(schema, name)} ORDER BY p.parameter_id`);
      return rows.map((r) => ({ name: r.nm || '', type: typeDisplay(r.ty, r.ml, r.pr, r.sc), output: r.ou === '1' || r.ou === 1, id: Number(r.id) }));
    });
  }
}

/** Identificador precisa de [..]? (espaços, símbolos, começa com dígito, palavra reservada) */
export function needsQuote(name) {
  return !/^[\p{L}_][\p{L}\p{N}_@#$]*$/u.test(name) || KEYWORDS.has(name.toUpperCase());
}
export const quoteIfNeeded = (name) => (needsQuote(name) ? qn(name) : name);

/** Maiúsculas/minúsculas ao inserir palavra-chave: segue o que foi digitado, a menos que `forceUpper`. */
export function keywordCase(word, typed, forceUpper) {
  if (forceUpper || !typed || typed !== typed.toLowerCase()) return word.toUpperCase();
  return word.toLowerCase();
}

// =============================================================================================
// 6. Componente de editor (DOM)
// =============================================================================================
const DEFAULT_SETTINGS = {
  fontFamily: '', fontSize: 13, tabSize: 4, insertSpaces: true, wordWrap: false, lineNumbers: true,
  intellisense: true, autoCloseBrackets: true, highlightCurrentLine: true, uppercaseKeywords: false,
};
const MAX_WRAP_LINES = 4000; // acima disto a quebra automática é ignorada (a camada de realce não é virtualizada)
const MAX_HL_LINE = 20000;   // linhas maiores não recebem realce
const OVERSCAN = 40;
const TYPE_CLASS = {
  keyword: 't-kw', function: 't-fn', datatype: 't-ty', sysproc: 't-sp', variable: 't-var', string: 't-str', number: 't-num',
  comment: 't-cm', operator: 't-op', batch: 't-kw t-go', sqlcmd: 't-cmd', identifier: '', punct: '', other: '',
};
const ZOOMS = [100, 125, 150, 200, 300, 400];
let globalZoom = 100; // o zoom vale para todos os editores (como no SSMS)
const zoomListeners = new Set();
const escHtml = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
const escAttr = (s) => escHtml(String(s)).replace(/"/g, '&quot;');
const isWordCh = (c) => !!c && /[\p{L}\p{N}_@#$]/u.test(c);
const schemaCaches = new WeakMap(); // ServerNode → Map(banco em minúsculas → SchemaCache), compartilhado entre editores
let editorSeq = 0;
const findState = { text: '', replace: '', matchCase: false, wholeWord: false, regex: false }; // compartilhado (como no SSMS)

function cacheFor(server, db) {
  if (!server) return null;
  let m = schemaCaches.get(server);
  if (!m) schemaCaches.set(server, (m = new Map()));
  const key = String(db || '').toLowerCase();
  let c = m.get(key);
  if (!c) {
    c = new SchemaCache((sql) => studio.query(server, sql, db ? { db } : {}));
    m.set(key, c);
  }
  return c;
}
function clearCaches(server) { const m = schemaCaches.get(server); if (m) for (const c of m.values()) c.clear(); }

/** Estado ao final de uma linha sem gerar tokens (rápido para linhas sem aspas/colchetes/comentário de bloco). */
function lineEndState(line, st) {
  if (st === 0 && !/['"[]|\/\*/.test(line)) return 0;
  return scan(line, st, () => {});
}

export function createEditor(container, opts = {}) {
  if (!UI) throw new Error('createEditor exige um ambiente com DOM.');
  const { h, icon } = UI;
  const id = ++editorSeq;
  const textMode = opts.language === 'text';
  const explicit = { wordWrap: 'wordWrap' in opts, lineNumbers: 'lineNumbers' in opts };
  let cfg = { ...DEFAULT_SETTINGS, ...(studio.settings?.editor || {}), ...(opts.settings || {}) };
  if (explicit.wordWrap) cfg.wordWrap = !!opts.wordWrap;
  if (explicit.lineNumbers) cfg.lineNumbers = opts.lineNumbers !== false;
  let readOnly = !!opts.readOnly;
  let server = opts.server || null, curDb = opts.db || '';
  let zoom = 100;
  let destroyed = false;

  // ----- DOM -----
  const ta = h('textarea', {
    class: 'ed-ta', spellcheck: false, autocomplete: 'off', autocapitalize: 'off', autocorrect: 'off', wrap: 'off',
    'aria-label': 'Editor de texto', readOnly, value: '',
  });
  ta.setAttribute('autocorrect', 'off');
  const linesEl = h('div', { class: 'ed-lines' });
  const curLineEl = h('div', { class: 'ed-curline' });
  const hlInner = h('div', { class: 'ed-hl-inner' }, linesEl);
  const hl = h('div', { class: 'ed-hl', 'aria-hidden': 'true' }, curLineEl, hlInner);
  const measure = h('span', { class: 'ed-measure' }, 'M'.repeat(50));
  const view = h('div', { class: 'ed-view' }, hl, ta, measure);
  const gutterInner = h('div', { class: 'ed-gutter-inner' });
  const gutter = h('div', { class: 'ed-gutter' }, gutterInner);
  const body = h('div', { class: 'ed-body' }, gutter, view);
  const zoomSel = h('select', { class: 'ed-zoom', title: 'Zoom', onchange: () => setZoom(Number(zoomSel.value)) },
    ZOOMS.map((z) => h('option', { value: z }, z + ' %')));
  const foot = h('div', { class: 'ed-foot' }, zoomSel);
  const tip = h('div', { class: 'ed-tip', hidden: true });
  const root = h('div', { class: 'ed-root' + (textMode ? ' ed-text' : '') + (readOnly ? ' ed-readonly' : ''), dataset: { editor: String(id) } }, body, foot, tip);
  container.append(root);
  zoomSel.value = '100';

  // ----- estado -----
  let value = '';
  let lines = [''], starts = [0];
  let lineEnd = [], valid = 0;
  let charW = 8, lh = 18, fs = 13, padX = 6, padY = 3;
  let wrapOn = false;
  let rsFrom = 0, rsTo = -1;        // faixa de linhas renderizada (virtual)
  let raf = 0, dirty = true;
  let errors = new Map();           // linha (0-based) → mensagem
  let matches = [];                 // ocorrências de Localizar: [{s,e}] (ordenadas)
  let curMatch = -1;                // índice da ocorrência atual (realce mais forte)
  let bracket = null;               // [off1, off2]
  let lastSel = [-1, -1];
  let selBefore = [0, 0];
  let composing = false, compStart = null;
  let pairs = [];                   // fechamentos automáticos pendentes [{pos, ch}]
  let chordK = 0;
  const undoStack = [], redoStack = [];
  let lastInputType = '';

  const unit = () => (cfg.insertSpaces ? ' '.repeat(Math.max(1, cfg.tabSize | 0)) : '\t');
  const settingsRef = () => studio.settings?.editor || cfg;

  // ----- linhas -----
  function rebuildLines() {
    lines = value.split('\n');
    starts = new Array(lines.length);
    let o = 0;
    for (let i = 0; i < lines.length; i++) { starts[i] = o; o += lines[i].length + 1; }
    wrapOn = !!cfg.wordWrap && lines.length <= MAX_WRAP_LINES;
  }
  const lineOf = (off) => lineOfOffset(starts, Math.max(0, Math.min(off, value.length)));
  const lineEndOff = (i) => starts[i] + lines[i].length;
  // lineEnd[i] = estado do léxico ao final da linha i; só as linhas < valid estão calculadas (re-tokenização incremental:
  // uma edição na linha L só invalida de L em diante, e só o que está visível é recalculado)
  const invalidateFrom = (l) => { if (l < valid) valid = l; };
  const startState = (i) => { if (i === 0) return 0; ensureStates(i - 1); return lineEnd[i - 1]; };
  function ensureStates(upTo) {
    let st = valid ? lineEnd[valid - 1] : 0;
    while (valid <= upTo && valid < lines.length) {
      st = lineEndState(lines[valid], st);
      lineEnd[valid++] = st;
    }
  }

  // ----- métricas -----
  function applyMetrics() {
    const sz = (Number(cfg.fontSize) || 13) * zoom / 100;
    fs = Math.round(sz * 100) / 100;
    lh = Math.round(fs * 1.45);
    root.style.setProperty('--ed-fs', fs + 'px');
    root.style.setProperty('--ed-lh', lh + 'px');
    root.style.setProperty('--ed-tab', String(Math.max(1, cfg.tabSize | 0)));
    root.style.setProperty('--ed-font', cfg.fontFamily ? cfg.fontFamily : 'var(--font-mono, Consolas, monospace)');
    root.classList.toggle('ed-wrap', wrapOn);
    root.classList.toggle('ed-nonum', !cfg.lineNumbers);
    ta.wrap = wrapOn ? 'soft' : 'off';
    const w = measure.getBoundingClientRect().width / 50;
    if (w > 0) charW = w; else charW = fs * 0.6;
  }
  function layout() {
    if (!root.isConnected) return;
    applyMetrics();
    const digits = Math.max(3, String(lines.length).length);
    gutter.style.width = cfg.lineNumbers ? Math.ceil(digits * charW + 30) + 'px' : '0px';
    hl.style.width = ta.clientWidth + 'px';
    hl.style.height = ta.clientHeight + 'px';
    dirty = true;
    schedule();
  }
  const schedule = () => { if (!raf && !destroyed) raf = requestAnimationFrame(render); };
  const invalidate = () => { dirty = true; schedule(); };

  // ----- renderização -----
  function lineTop(i) {
    if (!wrapOn) return padY + i * lh;
    const c = linesEl.children[i];
    return c ? padY + c.offsetTop : padY + i * lh;
  }
  function lineHeightOf(i) {
    if (!wrapOn) return lh;
    const c = linesEl.children[i];
    return c ? c.offsetHeight : lh;
  }
  function lineAtY(y) { // y em coordenadas de conteúdo (já somado o scroll)
    if (!wrapOn) return Math.max(0, Math.min(lines.length - 1, Math.floor((y - padY) / lh)));
    let lo = 0, hi = lines.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (lineTop(mid) <= y) lo = mid; else hi = mid - 1;
    }
    return lo;
  }

  function lineHtml(i, st) {
    const text = lines[i];
    const ls = starts[i], len = text.length;
    const toks = len > MAX_HL_LINE || textMode ? [] : scanLine(text, st).toks;
    const rg = [];
    if (matches.length && len) {
      let lo = 0, hi = matches.length;
      while (lo < hi) { const m = (lo + hi) >> 1; if (matches[m].e <= ls) lo = m + 1; else hi = m; }
      for (let k = lo; k < matches.length && matches[k].s <= ls + len; k++) {
        const m = matches[k];
        rg.push([Math.max(0, m.s - ls), Math.min(len, m.e - ls), k === curMatch ? 'm-cur' : 'm-find']);
      }
    }
    if (bracket) for (const b of bracket) if (b >= ls && b < ls + len) rg.push([b - ls, b - ls + 1, 'm-br']);
    let html;
    if (!toks.length && !rg.length) html = escHtml(text);
    else {
      const cuts = new Set([0, len]);
      for (const t of toks) { cuts.add(t[0]); cuts.add(t[1]); }
      for (const r of rg) { cuts.add(r[0]); cuts.add(r[1]); }
      const arr = [...cuts].sort((a, b) => a - b);
      let ti = 0;
      html = '';
      for (let k = 0; k + 1 < arr.length; k++) {
        const a = arr[k], b = arr[k + 1];
        if (a === b) continue;
        while (ti < toks.length && toks[ti][1] <= a) ti++;
        let cls = ti < toks.length && toks[ti][0] <= a ? TYPE_CLASS[toks[ti][2]] : '';
        for (const r of rg) if (r[0] <= a && r[1] >= b) cls += (cls ? ' ' : '') + r[2];
        const s = escHtml(text.slice(a, b));
        html += cls ? `<span class="${cls}">${s}</span>` : s;
      }
    }
    return html;
  }

  function render() {
    raf = 0;
    if (destroyed || !root.isConnected) return;
    if (!ta.clientHeight) { dirty = true; return; }
    const n = lines.length;
    const top = ta.scrollTop, vh = ta.clientHeight;
    let from, to;
    if (wrapOn) { from = 0; to = n - 1; }
    else {
      from = Math.max(0, Math.floor((top - padY) / lh));
      to = Math.min(n - 1, Math.ceil((top + vh - padY) / lh));
      if (!dirty && rsFrom <= rsTo && (from >= rsFrom + 10 || rsFrom === 0) && (to <= rsTo - 10 || rsTo === n - 1)) { syncScroll(); return; }
      from = Math.max(0, from - OVERSCAN); to = Math.min(n - 1, to + OVERSCAN);
    }
    dirty = false;
    ensureStates(to);
    let htmlOut = '';
    for (let i = from; i <= to; i++) {
      const inner = lineHtml(i, i === 0 ? 0 : lineEnd[i - 1]);
      const e = errors.has(i);
      htmlOut += `<div class="ed-l${e ? ' ed-err' : ''}">${e ? '<span class="ed-ul">' + inner + '</span>' : inner}</div>`;
    }
    linesEl.innerHTML = htmlOut;
    rsFrom = from; rsTo = to;
    linesEl.style.top = (wrapOn ? padY : padY + from * lh) + 'px';
    renderGutter(from, to);
    syncScroll();
    updateCurLine();
  }

  function renderGutter(from, to) {
    if (!cfg.lineNumbers) { gutterInner.textContent = ''; return; }
    let g = '';
    for (let i = from; i <= to; i++) {
      const msg = errors.get(i);
      g += `<div class="ed-gl${msg != null ? ' err' : ''}" style="top:${lineTop(i)}px;height:${wrapOn ? lineHeightOf(i) : lh}px;line-height:${lh}px" data-l="${i}"${msg != null ? ` title="${escAttr(msg)}"` : ''}>${i + 1}</div>`;
    }
    gutterInner.innerHTML = g;
    lastSel = [ta.selectionStart, ta.selectionEnd];
    markGutter();
  }

  function syncScroll() {
    const x = ta.scrollLeft, y = ta.scrollTop;
    hlInner.style.transform = `translate(${-x}px, ${-y}px)`;
    gutterInner.style.transform = `translateY(${-y}px)`;
    curLineEl.style.transform = `translateY(${-y}px)`;
  }

  function updateCurLine() {
    const on = cfg.highlightCurrentLine && !textMode && ta.selectionStart === ta.selectionEnd && document.activeElement === ta;
    curLineEl.style.display = on ? '' : 'none';
    if (!on) return;
    const i = lineOf(ta.selectionStart);
    curLineEl.style.top = lineTop(i) + 'px';
    curLineEl.style.height = lineHeightOf(i) + 'px';
  }

  // ----- coordenadas -----
  function caretXY(off) { // relativo ao topo/esquerda de `view` (já considera scroll)
    const li = lineOf(off), col = off - starts[li];
    if (!wrapOn) return { x: padX + visualColumn(lines[li], col, cfg.tabSize) * charW - ta.scrollLeft, y: lineTop(li) - ta.scrollTop, h: lh };
    const el = linesEl.children[li];
    const vr = view.getBoundingClientRect();
    if (el && lines[li].length) {
      const r = rangeAt(el, col);
      if (r) return { x: r.left - vr.left, y: r.top - vr.top, h: r.height || lh };
    }
    return { x: padX, y: lineTop(li) - ta.scrollTop, h: lh };
  }
  function rangeAt(el, col) {
    let left = col;
    const w = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    let node, last = null;
    while ((node = w.nextNode())) {
      last = node;
      if (left <= node.length) {
        const r = document.createRange();
        r.setStart(node, left); r.setEnd(node, left);
        const rect = r.getClientRects()[0] || (node.length ? (() => { r.setStart(node, Math.max(0, left - 1)); r.setEnd(node, Math.max(0, left)); const q = r.getClientRects()[0]; return q ? { left: q.right, top: q.top, height: q.height } : null; })() : null);
        return rect;
      }
      left -= node.length;
    }
    if (last) { const r = document.createRange(); r.setStart(last, last.length); r.setEnd(last, last.length); return r.getClientRects()[0] || null; }
    return null;
  }
  function ensureVisible(off, center = false) {
    const li = lineOf(off);
    const top = lineTop(li), hgt = lineHeightOf(li), vh = ta.clientHeight;
    if (center) ta.scrollTop = Math.max(0, top - (vh - hgt) / 2);
    else if (top < ta.scrollTop) ta.scrollTop = top - padY;
    else if (top + hgt > ta.scrollTop + vh) ta.scrollTop = top + hgt - vh + padY;
    if (!wrapOn) {
      const x = padX + visualColumn(lines[li], off - starts[li], cfg.tabSize) * charW;
      if (x < ta.scrollLeft) ta.scrollLeft = Math.max(0, x - 40);
      else if (x + 8 > ta.scrollLeft + ta.clientWidth) ta.scrollLeft = x - ta.clientWidth + 60;
    }
    syncScroll(); invalidate();
  }

  // ----- modelo de texto: edição, undo/redo -----
  const nlCount = (s) => { let n = 0, k = s.indexOf('\n'); while (k >= 0) { n++; k = s.indexOf('\n', k + 1); } return n; };
  const normNl = (s) => String(s ?? '').replace(/\r\n?/g, '\n');

  // `line` = linha do início da edição ANTES dela; marcas de erro da linha editada somem (a mensagem ficou velha)
  function shiftMarks(pos, delLen, insLen, del, ins, line) {
    if (pairs.length) pairs = pairs.filter((p) => p < pos || p >= pos + delLen).map((p) => (p >= pos + delLen ? p + insLen - delLen : p));
    if (errors.size) {
      const dl = nlCount(del), il = nlCount(ins);
      const next = new Map();
      for (const [l, m] of errors) {
        if (l < line) next.set(l, m);
        else if (l > line + dl) next.set(l + il - dl, m);
      }
      if (next.size !== errors.size || [...next].some(([l, m]) => errors.get(l) !== m)) errors = next;
    }
  }

  /** Atualiza o modelo depois que `ta.value` já mudou. */
  function changed(pos, del, ins, before, after, rec) {
    const l = lineOf(pos); // linha antes da edição
    value = ta.value;
    rebuildLines();
    invalidateFrom(l);
    shiftMarks(pos, del.length, ins.length, del, ins, l);
    if (rec) {
      const now = Date.now(), last = undoStack[undoStack.length - 1];
      const kind = rec.merge;
      let merged = false;
      if (kind && last && last.kind === kind && now - last.t < 1500) {
        if (kind === 'type' && del === '' && last.del !== null && pos === last.pos + last.ins.length && !(ins === '\n' || (/^\s/.test(ins) && !/\s$/.test(last.ins)))) { last.ins += ins; merged = true; }
        else if (kind === 'bs' && ins === '' && last.ins === '' && pos + del.length === last.pos) { last.pos = pos; last.del = del + last.del; merged = true; }
        else if (kind === 'del' && ins === '' && last.ins === '' && pos === last.pos) { last.del += del; merged = true; }
      }
      if (merged) { last.after = after; last.t = now; }
      else {
        undoStack.push({ pos, del, ins, before, after, t: now, kind });
        if (undoStack.length > 3000) undoStack.shift();
      }
      redoStack.length = 0;
    }
    layoutGutterWidth();
    invalidate();
    if (findOpen) scheduleFind();
    if (!rec || rec.fire !== false) { try { opts.onChange?.(value); } catch (e) { console.error(e); } }
  }

  let lastDigits = 0;
  function layoutGutterWidth() {
    const digits = Math.max(3, String(lines.length).length);
    if (digits !== lastDigits) {
      lastDigits = digits;
      gutter.style.width = cfg.lineNumbers ? Math.ceil(digits * charW + 30) + 'px' : '0px';
    }
  }

  /** Troca [pos, pos+delLen) por `ins` (programático, desfazível). sel = [ini, fim] após a edição. */
  function replaceRange(pos, delLen, ins, o = {}) {
    if (readOnly && !o.force) return false;
    ins = normNl(ins);
    pos = Math.max(0, Math.min(pos, value.length));
    delLen = Math.max(0, Math.min(delLen, value.length - pos));
    const del = value.slice(pos, pos + delLen);
    const before = [ta.selectionStart, ta.selectionEnd];
    if (del === ins) { if (o.sel) setSel(o.sel[0], o.sel[1]); return false; }
    ta.setRangeText(ins, pos, pos + delLen, 'end');
    const sel = o.sel || [pos + ins.length, pos + ins.length];
    ta.setSelectionRange(sel[0], sel[1]);
    changed(pos, del, ins, before, sel, o.record === false ? null : { merge: o.merge || null, fire: o.fire });
    selectionMoved(true);
    return true;
  }
  function setSel(a, b = a, dir) {
    a = Math.max(0, Math.min(a, value.length)); b = Math.max(0, Math.min(b, value.length));
    ta.setSelectionRange(Math.min(a, b), Math.max(a, b), dir);
    selectionMoved(true);
  }

  function applyHistory(rec, undo) {
    const pos = rec.pos, from = undo ? rec.ins : rec.del, to = undo ? rec.del : rec.ins;
    ta.setRangeText(to, pos, pos + from.length, 'end');
    const sel = undo ? rec.before : rec.after;
    ta.setSelectionRange(sel[0], sel[1]);
    changed(pos, from, to, null, sel, null);
    selectionMoved(true);
    ensureVisible(sel[1]);
  }
  function undo() {
    if (readOnly) return;
    const r = undoStack.pop();
    if (!r) return;
    redoStack.push(r);
    applyHistory(r, true);
  }
  function redo() {
    if (readOnly) return;
    const r = redoStack.pop();
    if (!r) return;
    undoStack.push(r);
    applyHistory(r, false);
  }

  // ----- seleção / cursor -----
  function lineColAt(off) {
    const l = lineOf(off);
    return { line: l + 1, col: visualColumn(lines[l], off - starts[l], cfg.tabSize) + 1, ch: off - starts[l] + 1 };
  }
  function findBracket() {
    bracket = null;
    if (textMode || ta.selectionStart !== ta.selectionEnd) return;
    const off = ta.selectionStart;
    const cand = (value[off - 1] === ')' || value[off - 1] === '(') ? off - 1 : (value[off] === '(' || value[off] === ')') ? off : -1;
    if (cand < 0) return;
    const li = lineOf(cand), l0 = Math.max(0, li - 300), l1 = Math.min(lines.length - 1, li + 300);
    const base = starts[l0];
    const text = value.slice(base, lineEndOff(l1));
    const pts = [];
    scan(text, startState(l0), (type, s, e) => { if (type === 'punct' && (text[s] === '(' || text[s] === ')')) pts.push(base + s); });
    const idx = pts.indexOf(cand);
    if (idx < 0) return;
    const open = value[cand] === '(';
    let depth = 0;
    for (let k = idx; open ? k < pts.length : k >= 0; open ? k++ : k--) {
      depth += (value[pts[k]] === '(') === open ? 1 : -1;
      if (depth === 0) { bracket = [cand, pts[k]]; return; }
    }
  }
  let curTimer = 0;
  function selectionMoved(force) {
    const a = ta.selectionStart, b = ta.selectionEnd;
    if (!force && a === lastSel[0] && b === lastSel[1]) return;
    lastSel = [a, b];
    const old = bracket;
    findBracket();
    if (old || bracket) invalidate();
    for (const g of gutterInner.querySelectorAll('.ed-gl.cur')) g.classList.remove('cur');
    markGutter();
    updateCurLine();
    if (ac.open) ac.onCaret();
    sig.onCaret();
    if (!curTimer) curTimer = requestAnimationFrame(() => {
      curTimer = 0;
      if (destroyed) return;
      const p = lineColAt(ta.selectionEnd === lastSel[1] && ta.selectionDirection === 'backward' ? ta.selectionStart : lastSel[1]);
      opts.onCursor?.({ line: p.line, col: p.col, sel: lastSel[1] - lastSel[0], ch: p.ch });
    });
  }
  function markGutter() {
    if (!cfg.lineNumbers) return;
    const la = lineOf(lastSel[0]);
    let lb = lineOf(lastSel[1]);
    if (lb > la && lastSel[1] === starts[lb]) lb--;
    for (let i = la; i <= lb; i++) gutterInner.querySelector(`.ed-gl[data-l="${i}"]`)?.classList.add('cur');
  }

  // ----- operações de edição (todas desfazíveis) -----
  const selRange = () => [ta.selectionStart, ta.selectionEnd];
  /** Linhas tocadas pela seleção [la, lb] (não inclui a última se a seleção termina no início dela). */
  function selLines() {
    const [a, b] = selRange();
    const la = lineOf(a);
    let lb = lineOf(b);
    if (lb > la && b === starts[lb]) lb--;
    return [la, lb];
  }
  function transformLines(fn) {
    if (readOnly) return;
    const [la, lb] = selLines();
    const s = starts[la], e = lineEndOff(lb);
    const [a, b] = selRange();
    const old = value.slice(s, e), nw = fn(old);
    if (nw === old) return;
    const keepCaret = a === b;
    const ns = keepCaret ? [Math.min(s + nw.length, Math.max(s, a + (nw.length - old.length))), 0] : [s, s + nw.length];
    replaceRange(s, e - s, nw, { sel: keepCaret ? [ns[0], ns[0]] : ns });
  }
  const commentSelection = () => transformLines((t) => toggleLineComments(t, 'comment'));
  const uncommentSelection = () => transformLines((t) => toggleLineComments(t, 'uncomment'));
  const indentSelection = () => transformLines((t) => shiftLines(t, unit(), 1, cfg.tabSize));
  const outdentSelection = () => transformLines((t) => shiftLines(t, unit(), -1, cfg.tabSize));
  function mapSelection(fn) {
    if (readOnly) return;
    let [a, b] = selRange();
    if (a === b) { a = 0; b = value.length; }
    const old = value.slice(a, b), nw = fn(old);
    if (nw !== old) replaceRange(a, b - a, nw, { sel: [a, a + nw.length] });
  }
  const toUpperCase = () => mapSelection((t) => t.toUpperCase());
  const toLowerCase = () => mapSelection((t) => t.toLowerCase());
  function formatSelection() {
    if (readOnly) return;
    const [a, b] = selRange();
    if (a === b) { const nw = formatSql(value); if (nw !== value) replaceRange(0, value.length, nw, { sel: [0, 0] }); return; }
    const s = starts[lineOf(a)], e = b;
    const old = value.slice(s, e), nw = formatSql(old);
    if (nw !== old) replaceRange(s, e - s, nw, { sel: [s, s + nw.length] });
  }
  function duplicateLine() {
    if (readOnly) return;
    const [la, lb] = selLines();
    const s = starts[la], e = lineEndOff(lb), blk = value.slice(s, e);
    const [a, b] = selRange();
    replaceRange(e, 0, '\n' + blk, { sel: [a + blk.length + 1, b + blk.length + 1] });
  }
  function deleteLine() {
    if (readOnly) return;
    const [la, lb] = selLines();
    const s = lb < lines.length - 1 ? starts[la] : Math.max(0, starts[la] - (la > 0 ? 1 : 0));
    const e = lb < lines.length - 1 ? starts[lb + 1] : value.length;
    replaceRange(s, e - s, '', { sel: [s, s] });
  }
  function moveLines(dir) {
    if (readOnly) return;
    const [la, lb] = selLines();
    if (dir < 0 ? la === 0 : lb === lines.length - 1) return;
    const [a, b] = selRange();
    const s = starts[la], e = lineEndOff(lb), blk = value.slice(s, e);
    if (dir < 0) {
      const ps = starts[la - 1], prev = lines[la - 1];
      replaceRange(ps, e - ps, blk + '\n' + prev, { sel: [a - prev.length - 1, b - prev.length - 1] });
    } else {
      const ne = lineEndOff(lb + 1), next = lines[lb + 1];
      replaceRange(s, ne - s, next + '\n' + blk, { sel: [a + next.length + 1, b + next.length + 1] });
    }
  }
  function insertText(text) { replaceSelection(text); }
  function replaceSelection(text) {
    if (readOnly) return;
    const [a, b] = selRange();
    replaceRange(a, b - a, text);
    ensureVisible(ta.selectionEnd);
  }
  function insertSnippet(code) {
    const [a, b] = selRange();
    const li = lineOf(a), ind = /^[ \t]*/.exec(lines[li])[0];
    const sel = value.slice(a, b);
    let t = code.split('\n').map((l, i) => (i ? ind + l : l)).join('\n');
    const k = t.indexOf('$0');
    t = t.replace('$0', sel);
    const caret = k < 0 ? t.length : k + sel.length;
    replaceRange(a, b - a, t, { sel: [a + caret, a + caret] });
    ensureVisible(ta.selectionEnd);
    ta.focus();
  }
  function wrapSelection(fn) {
    if (readOnly) return;
    let [a, b] = selRange();
    if (a === b) { const l = lineOf(a); a = starts[l]; b = lineEndOff(l); }
    else { a = starts[lineOf(a)]; if (b > a && value[b - 1] === '\n') b--; }
    const li = lineOf(a), ind = /^[ \t]*/.exec(lines[li])[0];
    const body = value.slice(a, b).split('\n').map((l) => (l.startsWith(ind) ? l.slice(ind.length) : l)).join('\n');
    const t = fn(body, unit()).split('\n').map((l) => (l ? ind + l : l)).join('\n');
    replaceRange(a + 0, b - a, t, { sel: [a, a + t.length] });
  }
  function insertAtOffset(off, text) {
    if (readOnly) return;
    replaceRange(off, 0, text);
  }

  // ----- clipboard (menu de contexto) -----
  async function clipCopy(cut) {
    const [a, b] = selRange();
    let text = value.slice(a, b), whole = false;
    if (a === b) { const l = lineOf(a); text = lines[l] + '\n'; whole = true; }
    try { await navigator.clipboard.writeText(text); } catch { ta.focus(); document.execCommand(cut ? 'cut' : 'copy'); return; }
    if (cut && !readOnly) { if (whole) deleteLine(); else replaceRange(a, b - a, ''); }
    ta.focus();
  }
  async function clipPaste() {
    if (readOnly) return;
    ta.focus();
    let text;
    try { text = await navigator.clipboard.readText(); } catch { document.execCommand('paste'); return; }
    replaceSelection(text);
  }

  // ----- Localizar / Substituir -----
  let findOpen = false, findFrom = 0, findTo = -1, inSel = false, findTimer = 0;
  const fIn = h('input', { class: 'ed-f-in', placeholder: 'Localizar', spellcheck: false, 'aria-label': 'Localizar', autocomplete: 'off' });
  const rIn = h('input', { class: 'ed-f-in', placeholder: 'Substituir por', spellcheck: false, 'aria-label': 'Substituir por', autocomplete: 'off' });
  const fCount = h('span', { class: 'ed-f-count' });
  const mkToggle = (txt, title, key) => {
    const b = h('button', { class: 'ed-f-tg', type: 'button', title, 'aria-pressed': 'false', tabIndex: -1, onclick: () => {
      if (key === 'inSel') { inSel = !inSel; if (inSel) { const [a, b2] = selRange(); if (a === b2) inSel = false; else { findFrom = a; findTo = b2; } } b.classList.toggle('on', inSel); }
      else { findState[key] = !findState[key]; b.classList.toggle('on', findState[key]); }
      b.setAttribute('aria-pressed', String(key === 'inSel' ? inSel : findState[key]));
      computeMatches(true); fIn.focus();
    } }, txt);
    return b;
  };
  const tgCase = mkToggle('Aa', 'Diferenciar maiúsculas de minúsculas (Alt+C)', 'matchCase');
  const tgWord = mkToggle('ab', 'Palavra inteira (Alt+W)', 'wholeWord');
  const tgRegex = mkToggle('.*', 'Usar expressões regulares (Alt+E)', 'regex');
  const tgSel = mkToggle('☰', 'Na seleção (Alt+L)', 'inSel');
  const btn = (txt, title, fn, cls = '') => h('button', { class: 'ed-f-btn ' + cls, type: 'button', title, tabIndex: -1, onclick: fn }, txt);
  const expander = h('button', { class: 'ed-f-exp', type: 'button', title: 'Alternar Substituir (Ctrl+H)', tabIndex: -1, onclick: () => { setReplaceMode(!bar.classList.contains('ed-f-rep')); (bar.classList.contains('ed-f-rep') ? rIn : fIn).focus(); } }, '▸');
  const bar = h('div', { class: 'ed-find', hidden: true, role: 'search' },
    expander,
    h('div', { class: 'ed-f-rows' },
      h('div', { class: 'ed-f-row' }, fIn, tgCase, tgWord, tgRegex, tgSel, fCount,
        btn('↑', 'Localizar anterior (Shift+F3)', () => findStep(-1)), btn('↓', 'Localizar próximo (F3)', () => findStep(1)),
        btn('×', 'Fechar (Esc)', () => closeFind(), 'ed-f-x')),
      h('div', { class: 'ed-f-row ed-f-r2' }, rIn,
        btn('Substituir', 'Substituir (Enter)', () => doReplace()), btn('Substituir Tudo', 'Substituir Tudo (Ctrl+Alt+Enter)', () => doReplaceAll()))));
  root.append(bar);

  function setReplaceMode(on) { bar.classList.toggle('ed-f-rep', on); expander.textContent = on ? '▾' : '▸'; }
  function openFind(replaceMode) {
    const [a, b] = selRange();
    const selText = value.slice(a, b);
    if (selText && !selText.includes('\n') && selText.length < 200) { findState.text = selText; }
    fIn.value = findState.text; rIn.value = findState.replace;
    tgCase.classList.toggle('on', findState.matchCase); tgWord.classList.toggle('on', findState.wholeWord); tgRegex.classList.toggle('on', findState.regex);
    inSel = false; tgSel.classList.remove('on');
    findOpen = true; bar.hidden = false;
    setReplaceMode(!!replaceMode);
    computeMatches(false);
    (replaceMode && fIn.value ? rIn : fIn).focus();
    fIn.select();
  }
  function closeFind() {
    if (!findOpen) return;
    findOpen = false; bar.hidden = true;
    matches = []; curMatch = -1; invalidate();
    ta.focus();
  }
  const scheduleFind = () => { clearTimeout(findTimer); findTimer = setTimeout(() => computeMatches(false), 120); };
  function currentRegex() {
    const { re, error } = buildFindRegex(findState.text, findState);
    fIn.classList.toggle('bad', !!error);
    fIn.title = error || '';
    return re;
  }
  /** Recalcula as ocorrências; `jump` seleciona a próxima a partir do cursor. */
  function computeMatches(jump) {
    clearTimeout(findTimer);
    if (!findOpen) return;
    const re = currentRegex();
    const from = inSel ? findFrom : 0, to = inSel ? Math.min(findTo, value.length) : value.length;
    matches = re ? findAll(value, re, { from, to }).map((x) => ({ s: x.s, e: x.e })) : [];
    syncCurMatch();
    if (jump && matches.length) findStep(0);
    else { updateFindCount(); invalidate(); }
  }
  function syncCurMatch() {
    const [a, b] = selRange();
    curMatch = matches.findIndex((m) => m.s === a && m.e === b);
  }
  function updateFindCount(msg) {
    fCount.textContent = msg || (!findState.text ? '' : matches.length ? (curMatch >= 0 ? `${curMatch + 1} de ${matches.length}` : `${matches.length} resultados`) : 'Nenhum resultado');
    fCount.classList.toggle('none', !msg && !!findState.text && !matches.length);
  }
  /** dir: 1 próximo, -1 anterior, 0 = o primeiro a partir do início da seleção. Dá a volta no fim/início do texto. */
  function findStep(dir) {
    if (findOpen) return stepMatches(dir);
    // F3 com a barra fechada: procura sem abri-la (como o SSMS)
    if (!findState.text) { openFind(false); return; }
    const re = buildFindRegex(findState.text, findState).re;
    matches = re ? findAll(value, re).map((x) => ({ s: x.s, e: x.e })) : [];
    if (matches.length) stepMatches(dir);
    matches = []; curMatch = -1;
    invalidate();
  }
  function stepMatches(dir) {
    if (!matches.length) { computeMatches(false); if (!matches.length) { updateFindCount(); return; } }
    const [a, b] = selRange();
    let k, wrapped = false;
    if (dir >= 0) { const from = dir === 0 ? a : b; k = matches.findIndex((m) => m.s >= from); if (k < 0) { k = 0; wrapped = dir > 0; } }
    else { k = -1; for (let i = matches.length - 1; i >= 0; i--) if (matches[i].e <= a) { k = i; break; } if (k < 0) { k = matches.length - 1; wrapped = true; } }
    const m = matches[k];
    ta.setSelectionRange(m.s, m.e);
    selectionMoved(true);
    curMatch = k;
    updateFindCount(wrapped ? `${k + 1} de ${matches.length} (volta ao ${dir > 0 ? 'início' : 'fim'})` : undefined);
    ensureVisible(m.s, !isVisibleLine(lineOf(m.s)));
    invalidate();
  }
  function isVisibleLine(l) { const t = lineTop(l); return t >= ta.scrollTop && t + lh <= ta.scrollTop + ta.clientHeight; }
  function doReplace() {
    if (readOnly) return;
    findState.replace = rIn.value;
    const re = currentRegex();
    if (!re) return;
    const [a, b] = selRange();
    const hit = findAll(value, re, { from: a, to: b, empty: true }).find((x) => x.s === a && x.e === b);
    if (!hit) { findStep(0); return; }
    const rep = findState.regex ? expandReplacement(hit.m, rIn.value) : rIn.value;
    const hadEnd = inSel ? findTo : 0;
    replaceRange(a, b - a, rep, { sel: [a + rep.length, a + rep.length] });
    if (inSel) findTo = hadEnd + (rep.length - (b - a));
    computeMatches(false);
    findStep(0);
  }
  function doReplaceAll() {
    if (readOnly) return;
    findState.replace = rIn.value;
    const re = currentRegex();
    if (!re) return;
    const from = inSel ? findFrom : 0, to = inSel ? Math.min(findTo, value.length) : value.length;
    const hits = findAll(value, re, { from, to, empty: false });
    if (!hits.length) { updateFindCount(); return; }
    const s = hits[0].s, e = hits[hits.length - 1].e;
    const { text, count } = replaceAllIn(value, re, rIn.value, { regex: findState.regex, from: s, to: e });
    replaceRange(s, e - s, text, { sel: [s, s + text.length] });
    if (inSel) findTo = to + (text.length - (e - s));
    computeMatches(false);
    updateFindCount(`${count} ocorrência(s) substituída(s)`);
  }
  bar.addEventListener('keydown', (e) => {
    const k = e.key, mod = e.ctrlKey || e.metaKey;
    if (k === 'Escape') { e.preventDefault(); e.stopPropagation(); closeFind(); }
    else if (k === 'Enter' && mod && e.altKey) { e.preventDefault(); doReplaceAll(); }
    else if (k === 'Enter' && e.target === rIn) { e.preventDefault(); doReplace(); }
    else if (k === 'Enter' && e.target === fIn) { e.preventDefault(); findStep(e.shiftKey ? -1 : 1); }
    else if (k === 'F3') { e.preventDefault(); findStep(e.shiftKey ? -1 : 1); }
    else if (mod && !e.altKey && (k === 'f' || k === 'F')) { e.preventDefault(); openFind(bar.classList.contains('ed-f-rep')); }
    else if (mod && !e.altKey && (k === 'h' || k === 'H')) { e.preventDefault(); openFind(true); }
    else if (e.altKey && !mod && ['c', 'w', 'e', 'l'].includes(k.toLowerCase())) { e.preventDefault(); ({ c: tgCase, w: tgWord, e: tgRegex, l: tgSel })[k.toLowerCase()].click(); }
    e.stopPropagation();
  });
  fIn.addEventListener('input', () => { findState.text = fIn.value; computeMatches(true); });
  rIn.addEventListener('input', () => { findState.replace = rIn.value; });

  fIn.addEventListener('input', () => { findState.text = fIn.value; computeMatches(true); });
  rIn.addEventListener('input', () => { findState.replace = rIn.value; });

  // ----- IntelliSense: itens -----
  const currentCache = () => cacheFor(server, curDb);
  const OBJ_ICON = { U: 'table', V: 'view', P: 'procedure', PC: 'procedure', FN: 'function', FS: 'function', IF: 'function', TF: 'function', FT: 'function', SN: 'synonym', SO: 'sequence' };
  const OBJ_LABEL = { U: 'Tabela', V: 'Exibição', P: 'Procedimento armazenado', PC: 'Procedimento armazenado', FN: 'Função escalar', FS: 'Função escalar', IF: 'Função com valor de tabela embutida', TF: 'Função com valor de tabela', FT: 'Função com valor de tabela', SN: 'Sinônimo', SO: 'Sequência' };
  const OBJ_FILTER = {
    source: new Set(['U', 'V', 'IF', 'TF', 'FT', 'SN']), proc: new Set(['P', 'PC']),
    any: new Set(Object.keys(OBJ_ICON)),
  };
  const SYS_VARS = ['@@ERROR', '@@FETCH_STATUS', '@@IDENTITY', '@@NESTLEVEL', '@@PROCID', '@@ROWCOUNT', '@@SERVERNAME', '@@SPID', '@@TRANCOUNT', '@@VERSION', '@@LANGUAGE', '@@LOCK_TIMEOUT', '@@MAX_PRECISION', '@@OPTIONS', '@@SERVICENAME', '@@TEXTSIZE', '@@DBTS'];
  const dotted = (...parts) => parts.filter((p) => p != null && p !== '').map(quoteIfNeeded).join('.');
  const EMPTY_INFO = { schemas: [], objects: [] };

  let kwCache = null;
  const staticItems = () => {
    if (kwCache) return kwCache;
    const out = [];
    for (const w of [...KEYWORDS, 'GO']) out.push({ label: w, insert: w, glyph: 'kw', kind: 'keyword', sortRank: 3 });
    for (const w of FUNCTIONS) out.push({ label: w, insert: w, icon: 'function', kind: 'function', sortRank: 3, tipTitle: BUILTIN_SIGNATURES[w] || w + '(...)', tipBody: 'Função interna' });
    for (const w of DATATYPES) out.push({ label: w, insert: w, icon: 'type', kind: 'datatype', sortRank: 3, tipTitle: w.toLowerCase(), tipBody: 'Tipo de dados' });
    return (kwCache = out);
  };

  const colItem = (c, rank = 1, owner = '') => ({
    label: c.name, insert: quoteIfNeeded(c.name), icon: 'column', kind: 'column', sortRank: rank,
    tipTitle: c.name, tipBody: `${owner ? owner + ' · ' : ''}${c.type || ''}${c.type ? ', ' : ''}${c.nullable ? 'NULL' : 'NOT NULL'}${c.identity ? ', identity' : ''}`,
  });
  const objItem = (o, db, rank) => {
    const dflt = o.schema.toLowerCase() === 'dbo';
    return {
      label: dflt ? o.name : `${o.schema}.${o.name}`, insert: dflt ? quoteIfNeeded(o.name) : dotted(o.schema, o.name),
      icon: OBJ_ICON[o.type] || 'table', kind: 'object', objType: o.type, sortRank: o.system ? rank + 3 : rank,
      tipTitle: `${db ? db + '.' : ''}${o.schema}.${o.name}`, tipBody: OBJ_LABEL[o.type] || 'Objeto',
    };
  };
  const memberObjItem = (o, db, rank) => ({ ...objItem(o, db, rank), label: o.name, insert: quoteIfNeeded(o.name) });
  const schemaItem = (name, rank = 2) => ({ label: name, insert: quoteIfNeeded(name), icon: 'schema', kind: 'schema', sortRank: SYSTEM_SCHEMAS.has(name.toLowerCase()) ? rank + 3 : rank, tipTitle: name, tipBody: 'Esquema' });
  const dbItem = (d, rank = 0) => ({ label: d, insert: quoteIfNeeded(d), icon: 'database', kind: 'database', sortRank: rank, tipTitle: d, tipBody: 'Banco de dados' });
  const varItem = (v, rank) => ({ label: v.name, insert: v.name, glyph: 'var', kind: 'variable', sortRank: rank, tipTitle: v.name, tipBody: v.type || 'Variável' });

  const safe = async (fn, dflt) => { try { return await fn(); } catch { return dflt; } };
  async function resolveSourceTable(src) {
    const c = currentCache();
    if (!c) return null;
    const db = src.db || '';
    const info = await c.objects(db);
    const nm = src.name.toLowerCase();
    let hit;
    if (src.schema) hit = info.objects.find((o) => o.schema.toLowerCase() === src.schema.toLowerCase() && o.name.toLowerCase() === nm);
    else hit = info.objects.find((o) => o.schema.toLowerCase() === 'dbo' && o.name.toLowerCase() === nm) || info.objects.find((o) => o.name.toLowerCase() === nm);
    return hit ? { db, schema: hit.schema, name: hit.name, type: hit.type } : null;
  }
  const tableColumns = (db, schema, name) => safe(() => currentCache().columns(db || '', schema, name), []);
  async function sourceColumns(src) {
    if (src.derived) return (src.cols || []).map((n) => ({ name: n, type: '', nullable: true }));
    if (src.name.startsWith('#')) return tableColumns('tempdb', '', src.name);
    const t = await safe(() => resolveSourceTable(src), null);
    return t ? tableColumns(t.db, t.schema, t.name) : [];
  }

  async function buildItems(ctx, caret) {
    const c = currentCache();
    const items = [];
    const [stA, stB] = statementRange(value, caret);
    const stmt = value.slice(stA, stB);
    const filterObjs = (info, kind) => { const set = OBJ_FILTER[kind] || OBJ_FILTER.any; return info.objects.filter((o) => set.has(o.type)); };

    if (ctx.kind === 'database') return c ? (await safe(() => c.databases(), [])).map((d) => dbItem(d)) : [];
    if (ctx.kind === 'variable') {
      for (const v of declaredVariables(value.slice(0, ctx.start) + value.slice(ctx.end))) items.push(varItem(v, 0));
      for (const v of SYS_VARS) items.push({ label: v, insert: v, glyph: 'var', kind: 'variable', sortRank: 2, tipTitle: v, tipBody: 'Função de configuração' });
      return items;
    }
    if (ctx.kind === 'member') {
      const q = ctx.qualifier;
      const r = resolveQualifier(q, parseSources(stmt), caret - stA);
      if (r.kind === 'source') {
        for (const col of await sourceColumns(r.source)) items.push(colItem(col, 0, r.source.alias));
        return items;
      }
      if (!c) return items;
      const info = await safe(() => c.objects(''), EMPTY_INFO);
      const dbs = await safe(() => c.databases(), []);
      const find = (arr, n) => arr.find((x) => x.toLowerCase() === n.toLowerCase());
      const kind = ctx.objKind === 'expr' ? 'any' : ctx.objKind;
      const addObjs = (inf, schema, db) => { for (const o of filterObjs(inf, kind)) if (o.schema.toLowerCase() === schema.toLowerCase()) items.push(memberObjItem(o, db, 0)); };
      const colsOf = async (src) => { const t = await safe(() => resolveSourceTable(src), null); if (t) for (const col of await tableColumns(t.db, t.schema, t.name)) items.push(colItem(col, 0, t.name)); };
      if (q.length === 1) {
        const sch = find(info.schemas, q[0]);
        if (sch) addObjs(info, sch, '');
        const db = find(dbs, q[0]);
        if (db && !sch) for (const s of (await safe(() => c.objects(db), EMPTY_INFO)).schemas) items.push(schemaItem(s, 0));
        if (!sch && ctx.objKind === 'expr') await colsOf({ name: q[0] });
      } else if (q.length === 2) {
        const db = find(dbs, q[0]);
        if (q[1] === '') {
          if (db) addObjs(await safe(() => c.objects(db), EMPTY_INFO), 'dbo', db);
        } else {
          if (db) { const di = await safe(() => c.objects(db), EMPTY_INFO); const s = find(di.schemas, q[1]); if (s) addObjs(di, s, db); }
          else if (ctx.objKind === 'expr') await colsOf({ schema: q[0], name: q[1] });
        }
      } else if (q.length === 3) {
        const db = find(dbs, q[0]);
        if (db) await colsOf({ db, schema: q[1], name: q[2] });
      }
      return items;
    }

    const sources = parseSources(stmt);
    for (const s of sources) if (s.cte) items.push({ label: s.alias, insert: quoteIfNeeded(s.alias), icon: 'table', kind: 'object', sortRank: 0, tipTitle: s.alias, tipBody: 'Expressão de tabela comum' });
    if (ctx.kind === 'object') {
      if (c) {
        const info = await safe(() => c.objects(''), EMPTY_INFO);
        for (const s of info.schemas) items.push(schemaItem(s, 1));
        for (const o of filterObjs(info, ctx.objKind)) items.push(objItem(o, '', 1));
        for (const d of await safe(() => c.databases(), [])) items.push(dbItem(d, 4));
      }
      for (const w of ['SELECT', 'WITH']) items.push({ label: w, insert: w, glyph: 'kw', kind: 'keyword', sortRank: 5 });
      return items;
    }
    // geral: aliases e colunas das fontes do comando, variáveis, palavras-chave, funções, tipos e (com 2+ letras) objetos
    const seen = new Set();
    const cols = await Promise.all(sources.slice(0, 8).map((s) => sourceColumns(s).then((cs) => [s, cs])));
    for (const [s, cs] of cols) {
      if (!s.cte) items.push({ label: s.alias, insert: quoteIfNeeded(s.alias), icon: 'table', kind: 'object', sortRank: 0, tipTitle: s.alias, tipBody: s.derived ? 'Tabela derivada' : `${dotted(s.db, s.schema, s.name)} (alias)` });
      for (const col of cs) { const k = col.name.toLowerCase(); if (!seen.has(k)) { seen.add(k); items.push(colItem(col, 1, s.alias)); } }
    }
    for (const v of declaredVariables(value.slice(0, ctx.start) + value.slice(ctx.end))) items.push(varItem(v, 1));
    items.push(...staticItems());
    if (c && ctx.prefix.length >= 2) {
      const info = c.peekObjects('') || await safe(() => c.objects(''), EMPTY_INFO);
      for (const o of info.objects) if (!o.system) items.push(objItem(o, '', 4));
      for (const s of info.schemas) items.push(schemaItem(s, 5));
    }
    return items;
  }

  // ----- IntelliSense: lista de conclusão -----
  const acList = h('div', { class: 'ed-ac-list', role: 'listbox' });
  const acTip = h('div', { class: 'ed-ac-tip', hidden: true });
  const acEl = h('div', { class: 'ed-ac', hidden: true }, acList);
  root.append(acEl, acTip);
  const ctxKey = (c) => (c ? `${c.kind}|${c.objKind || ''}|${(c.qualifier || []).join('.').toLowerCase()}|${c.chainStart}` : '');
  const ROW_H = 20, AC_MAX = 500;
  const iconCache = new Map();
  const acIconHtml = (name) => {
    let s = iconCache.get(name);
    if (s == null) { s = icon(name).innerHTML; iconCache.set(name, s); }
    return s;
  };
  const acIcon = (it) => (it.icon ? acIconHtml(it.icon) : `<span class="ed-glyph g-${it.glyph}">${it.glyph === 'var' ? '@' : ''}</span>`);

  const ac = {
    open: false, items: [], base: [], sel: 0, key: '', ctx: null, req: 0, navigated: false,
    async show(manual) {
      if (readOnly || textMode || cfg.intellisense === false || ta.selectionStart !== ta.selectionEnd) return;
      const caret = ta.selectionStart;
      const ctx = completionContext(value, caret);
      if (!ctx) return ac.close();
      const key = ctxKey(ctx), req = ++ac.req;
      let base;
      try { base = await buildItems(ctx, caret); } catch (e) { console.debug('IntelliSense:', e); base = []; }
      if (req !== ac.req || destroyed || ta.selectionStart !== ta.selectionEnd) return;
      const ctx2 = completionContext(value, ta.selectionStart);
      if (!ctx2 || ctxKey(ctx2) !== key) return;
      ac.base = base; ac.key = key; ac.navigated = false;
      ac.apply(ctx2, true);
    },
    apply(ctx, fresh) {
      ac.ctx = ctx;
      const list = filterCompletions(ac.base, ctx.prefix);
      if (!list.length) return ac.close();
      const prev = !fresh && ac.items[ac.sel]?.label;
      ac.items = list;
      ac.sel = Math.max(0, prev ? list.findIndex((x) => x.label === prev) : 0);
      ac.render();
      ac.open = true;
      acEl.hidden = false;
      ac.position();
    },
    refresh() {
      if (!ac.open) return;
      const ctx = ta.selectionStart === ta.selectionEnd ? completionContext(value, ta.selectionStart) : null;
      if (!ctx) return ac.close();
      if (ctxKey(ctx) !== ac.key) return ac.close(); // saiu da palavra (espaço, vírgula...): a lista fecha
      ac.apply(ctx, false);
    },
    onCaret() {
      const ctx = ta.selectionStart === ta.selectionEnd ? completionContext(value, ta.selectionStart) : null;
      if (!ctx || ctxKey(ctx) !== ac.key) ac.close();
      else if (ctx.prefix !== ac.ctx.prefix) ac.apply(ctx, false);
    },
    render() {
      const max = Math.min(ac.items.length, AC_MAX);
      let s = '';
      for (let i = 0; i < max; i++) {
        const it = ac.items[i];
        s += `<div class="ed-ac-i${i === ac.sel ? ' sel' : ''}" data-i="${i}" role="option"><span class="ed-ac-ic">${acIcon(it)}</span><span class="ed-ac-lb">${escHtml(it.label)}</span></div>`;
      }
      acList.innerHTML = s;
      acList.style.height = Math.min(max, 12) * ROW_H + 4 + 'px';
      ac.scrollToSel();
    },
    scrollToSel() {
      const top = ac.sel * ROW_H, vh = acList.clientHeight || 12 * ROW_H;
      if (top < acList.scrollTop) acList.scrollTop = top;
      else if (top + ROW_H > acList.scrollTop + vh) acList.scrollTop = top + ROW_H - vh + 4;
    },
    move(d) {
      const n = Math.min(ac.items.length, AC_MAX);
      if (!n) return;
      ac.sel = Math.max(0, Math.min(n - 1, ac.sel + d));
      ac.navigated = true;
      acList.querySelector('.ed-ac-i.sel')?.classList.remove('sel');
      acList.children[ac.sel]?.classList.add('sel');
      ac.scrollToSel();
      ac.showTip();
    },
    showTip() {
      const it = ac.items[ac.sel];
      if (!it?.tipTitle || !ac.open) { acTip.hidden = true; return; }
      acTip.innerHTML = `<b>${escHtml(it.tipTitle)}</b>${it.tipBody ? `<div>${escHtml(it.tipBody)}</div>` : ''}`;
      acTip.hidden = false;
      const rr = root.getBoundingClientRect(), pr = acEl.getBoundingClientRect(), row = acList.children[ac.sel]?.getBoundingClientRect();
      let left = pr.right - rr.left + 2;
      if (left + acTip.offsetWidth > rr.width - 2) left = Math.max(2, pr.left - rr.left - acTip.offsetWidth - 2);
      acTip.style.left = left + 'px';
      acTip.style.top = Math.max(0, (row ? row.top : pr.top) - rr.top) + 'px';
    },
    position() {
      const caret = caretXY(ac.ctx ? ac.ctx.start : ta.selectionStart);
      const vr = view.getBoundingClientRect(), rr = root.getBoundingClientRect();
      let x = vr.left - rr.left + caret.x, y = vr.top - rr.top + caret.y + caret.h + 1;
      const w = acEl.offsetWidth, hh = acEl.offsetHeight;
      if (x + w > rr.width - 4) x = Math.max(2, rr.width - w - 4);
      if (y + hh > rr.height - 2) { const up = vr.top - rr.top + caret.y - hh - 1; if (up >= 0) y = up; }
      acEl.style.left = Math.max(0, x) + 'px';
      acEl.style.top = Math.max(0, y) + 'px';
      ac.showTip();
    },
    accept(i = ac.sel) {
      const it = ac.items[i];
      const ctx = completionContext(value, ta.selectionStart) || ac.ctx;
      ac.close();
      if (!it || !ctx) return;
      let end = ctx.end;
      while (end < value.length && isWordCh(value[end])) end++;
      let text = it.insert;
      if (it.kind === 'keyword' || it.kind === 'function' || it.kind === 'datatype') text = keywordCase(text, ctx.prefix, cfg.uppercaseKeywords);
      if (ctx.quoted) {
        const open = value[ctx.start];
        if (open === '[' && value[end] === ']') end++;
        else if (open === '"' && value[end] === '"') end++;
        if (it.kind !== 'keyword') text = open === '"' ? '"' + it.label.replace(/"/g, '""') + '"' : qn(it.label);
      }
      replaceRange(ctx.start, end - ctx.start, text);
      ensureVisible(ta.selectionEnd);
    },
    close() {
      ac.req++;
      if (!ac.open) return;
      ac.open = false; acEl.hidden = true; acTip.hidden = true; ac.items = [];
    },
    /** Abre a lista sozinha ao digitar (como o SSMS): após ".", após FROM/JOIN/INTO/UPDATE/EXEC/USE e ao escrever nomes. */
    onInput(ins) {
      if (readOnly || textMode || cfg.intellisense === false || composing || ta.selectionStart !== ta.selectionEnd) return;
      if (ac.open) { ac.refresh(); if (ac.open) return; }
      if (!ins) return;
      const last = ins[ins.length - 1], caret = ta.selectionStart;
      if (ins.length === 1 && last === '.') { ac.show(true); return; }
      if (ins.length === 1 && /\s/.test(last)) {
        const toks = tokenize(value.slice(statementRange(value, caret)[0], caret - 1)).filter((t) => t.type !== 'comment');
        const k = toks[toks.length - 1];
        const pre = value.slice(statementRange(value, caret)[0], caret - 1);
        if (k && k.type === 'keyword' && /^(FROM|JOIN|INTO|UPDATE|EXEC|EXECUTE|USE)$/i.test(k.text) && k.start + k.text.length === pre.length) ac.show(true);
        return;
      }
      if (ins.length === 1 && (isWordCh(last) || last === '[' || last === '"')) {
        const ctx = completionContext(value, caret);
        if (ctx && (ctx.quoted || /^[\p{L}_#@]/u.test(ctx.prefix))) ac.show(false);
      }
    },
  };
  acList.addEventListener('mousedown', (e) => e.preventDefault());
  acList.addEventListener('click', (e) => {
    const r = e.target.closest('.ed-ac-i');
    if (r) { ac.accept(Number(r.dataset.i)); ta.focus(); }
  });
  acList.addEventListener('mousemove', (e) => {
    const r = e.target.closest('.ed-ac-i');
    if (r && Number(r.dataset.i) !== ac.sel && (e.movementX || e.movementY)) {
      ac.sel = Number(r.dataset.i);
      acList.querySelector('.ed-ac-i.sel')?.classList.remove('sel');
      r.classList.add('sel');
      ac.showTip();
    }
  });

  // ----- IntelliSense: informações de parâmetro -----
  const sigEl = h('div', { class: 'ed-sig', hidden: true });
  root.append(sigEl);
  const sig = {
    open: false, info: null, req: 0,
    async build(at) {
      const parts = at.parts, nm = parts[parts.length - 1];
      const c = currentCache();
      if (c && server) {
        try {
          const db = parts.length === 3 ? parts[0] : '';
          const schema = parts.length >= 2 ? parts[parts.length - 2] : null;
          const info = await c.objects(db);
          const lower = nm.toLowerCase();
          const o = info.objects.find((x) => x.name.toLowerCase() === lower && (schema ? x.schema.toLowerCase() === schema.toLowerCase() : x.schema.toLowerCase() === 'dbo'))
            || (!schema ? info.objects.find((x) => x.name.toLowerCase() === lower) : null);
          if (o && ['P', 'PC', 'FN', 'FS', 'IF', 'TF', 'FT'].includes(o.type)) {
            const ps = await c.parameters(db, o.schema, o.name);
            const args = ps.filter((p) => p.id > 0).map((p) => `${p.name} ${p.type}${p.output ? ' OUTPUT' : ''}`);
            const ret = ps.find((p) => p.id === 0);
            const head = (db ? db + '.' : '') + o.schema + '.' + o.name;
            if (o.type === 'P' || o.type === 'PC') return at.exec ? { head: head + ' ', params: args, tail: '' } : { head: head + '(', params: args, tail: ')' };
            return { head: head + '(', params: args, tail: ')' + (ret ? ' RETURNS ' + ret.type : '') };
          }
        } catch { /* cai para as funções internas */ }
      }
      const b = parts.length === 1 && BUILTIN_SIGNATURES[nm.toUpperCase()];
      if (b) { const s = splitSignature(b); return { head: s.head + '(', params: s.params, tail: s.tail }; }
      return null;
    },
    async show() {
      if (textMode || composing) return;
      const at = signatureAt(value, ta.selectionStart);
      if (!at) return sig.hide();
      const req = ++sig.req;
      const info = await sig.build(at);
      if (req !== sig.req || destroyed) return;
      if (!info) return sig.hide();
      sig.info = info; sig.open = true;
      sig.paint(at.arg);
      sigEl.hidden = false;
      sig.position();
    },
    paint(arg) {
      const i = sig.info, last = i.params.length - 1;
      const variadic = last >= 0 && /\.\.\.|\[,/.test(i.params[last]);
      const cur = arg > last && variadic ? last : arg;
      sigEl.innerHTML = escHtml(i.head) + i.params.map((p, k) => `<span class="${k === cur ? 'ed-sig-cur' : ''}">${escHtml(p)}</span>`).join(', ') + escHtml(i.tail);
    },
    position() {
      const caret = caretXY(ta.selectionStart);
      const vr = view.getBoundingClientRect(), rr = root.getBoundingClientRect();
      let x = vr.left - rr.left + caret.x, y = vr.top - rr.top + caret.y - sigEl.offsetHeight - 2;
      if (y < 0) y = vr.top - rr.top + caret.y + caret.h + 2;
      if (x + sigEl.offsetWidth > rr.width - 4) x = Math.max(2, rr.width - sigEl.offsetWidth - 4);
      sigEl.style.left = Math.max(0, x) + 'px';
      sigEl.style.top = y + 'px';
    },
    hide() { sig.req++; if (!sig.open) return; sig.open = false; sigEl.hidden = true; },
    onCaret() {
      if (!sig.open) return;
      const at = ta.selectionStart === ta.selectionEnd ? signatureAt(value, ta.selectionStart) : null;
      if (!at) return sig.hide();
      sig.paint(at.arg); sig.position();
    },
    onInput(ins) {
      if (textMode || cfg.intellisense === false || composing || !ins) return;
      const last = ins[ins.length - 1];
      if (ins.length === 1 && (last === '(' || last === ',')) sig.show();
      else if (sig.open) sig.onCaret();
    },
  };

  // ----- coordenadas do mouse → deslocamento -----
  function offsetAtPoint(cx, cy) {
    const vr = view.getBoundingClientRect();
    const li = lineAtY(cy - vr.top + ta.scrollTop);
    if (wrapOn) return starts[li];
    const x = cx - vr.left + ta.scrollLeft - padX;
    const text = lines[li];
    let v = 0, i = 0;
    for (; i < text.length; i++) {
      const w = text[i] === '\t' ? cfg.tabSize - (v % cfg.tabSize) : 1;
      if (x < (v + w / 2) * charW) break;
      v += w;
    }
    return starts[li] + i;
  }

  // ----- tratamento de teclas digitadas -----
  const OPENERS = { '(': ')', '[': ']', "'": "'", '"': '"' };
  function insideLiteral(off) {
    const l = lineOf(off), col = off - starts[l];
    const { toks, end } = scanLine(lines[l].slice(0, col), startState(l));
    if (end !== 0) return true;
    const last = toks[toks.length - 1];
    return !!last && last[1] === col && last[2] === 'comment' && lines[l].startsWith('--', last[0]);
  }
  /** Auto-fechamento de ( [ ' " e sobrescrita do fechamento. Devolve true se tratou a tecla. */
  function handleTyped(ch) {
    const [a, b] = selRange();
    const close = OPENERS[ch];
    if (a === b && (ch === ')' || ch === ']' || ch === "'" || ch === '"') && value[a] === ch && pairs.includes(a)) {
      pairs = pairs.filter((p) => p !== a);
      setSel(a + 1);
      return true;
    }
    if (!close) return false;
    if (a !== b) {
      const sel = value.slice(a, b);
      replaceRange(a, b - a, ch + sel + close, { sel: [a + 1, b + 1] });
      return true;
    }
    if (insideLiteral(a)) return false;
    const prev = value[a - 1] || '', next = value[a] || '';
    if (ch === "'" || ch === '"') {
      const nPrefix = (prev === 'N' || prev === 'n') && !isWordCh(value[a - 2]);
      if ((isWordCh(prev) && !nPrefix) || isWordCh(next) || next === ch) return false;
    } else if (next && !/[\s)\]},;.]/.test(next)) return false;
    replaceRange(a, 0, ch + close, { sel: [a + 1, a + 1] });
    pairs.push(a + 1);
    return true;
  }
  function handleBackspacePair() {
    const [a, b] = selRange();
    if (a !== b || a === 0) return false;
    const open = value[a - 1];
    if (OPENERS[open] && value[a] === OPENERS[open] && pairs.includes(a)) {
      replaceRange(a - 1, 2, '', { sel: [a - 1, a - 1] });
      return true;
    }
    return false;
  }
  function handleEnter() {
    const [a, b] = selRange();
    const li = lineOf(a), line = lines[li], col = a - starts[li];
    const before = line.slice(0, col);
    let ind = /^[ \t]*/.exec(line)[0];
    if (ind.length > before.length) ind = ind.slice(0, before.length);
    let text;
    if (value[b] === ')' && before.endsWith('(') && a === b) text = '\n' + ind + unit() + '\n' + ind;
    else {
      const more = /(^|[\s;])BEGIN(\s+(TRY|CATCH))?\s*$/i.test(before) || /\($/.test(before) ? unit() : '';
      text = '\n' + ind + more;
    }
    const caret = a + (text.indexOf('\n', 1) > 0 ? text.indexOf('\n', 1) : text.length);
    replaceRange(a, b - a, text, { sel: [caret, caret] });
    ensureVisible(caret);
  }
  /** Com uppercaseKeywords: ao terminar uma palavra reservada digitada, converte-a para maiúsculas. */
  function upperLastWord(caretAfterTyped) {
    const end = caretAfterTyped - 1;
    let s = end;
    while (s > 0 && isWordCh(value[s - 1])) s--;
    if (s === end) return;
    const w = value.slice(s, end);
    if (w === w.toUpperCase() || !RESERVED.has(w.toUpperCase()) || insideLiteral(s + 1)) return;
    const [x, y] = selRange();
    replaceRange(s, end - s, w.toUpperCase(), { sel: [x, y], merge: null });
  }

  // ----- eventos do textarea -----
  ta.addEventListener('beforeinput', (e) => {
    selBefore = [ta.selectionStart, ta.selectionEnd];
    lastInputType = e.inputType;
    if (composing || e.isComposing) return;
    const t = e.inputType;
    if (t === 'historyUndo') { e.preventDefault(); undo(); }
    else if (t === 'historyRedo') { e.preventDefault(); redo(); }
    else if (t === 'insertText' && typeof e.data === 'string' && e.data.length === 1 && cfg.autoCloseBrackets !== false && !textMode) {
      if (handleTyped(e.data)) e.preventDefault();
    } else if (t === 'deleteContentBackward' && cfg.autoCloseBrackets !== false && handleBackspacePair()) e.preventDefault();
    else if ((t === 'insertLineBreak' || t === 'insertParagraph') && !textMode) { e.preventDefault(); handleEnter(); }
  });
  ta.addEventListener('input', (e) => {
    const nv = ta.value;
    if (nv === value) return;
    const d = diffRange(value, nv, selBefore[0]);
    const t = lastInputType;
    const merge = t === 'insertText' ? 'type' : t === 'deleteContentBackward' ? 'bs' : t === 'deleteContentForward' ? 'del' : null;
    changed(d.pos, d.del, d.ins, selBefore, [ta.selectionStart, ta.selectionEnd], { merge });
    selectionMoved(true);
    ensureVisible(ta.selectionEnd);
    if (!composing && !e.isComposing) {
      if (cfg.uppercaseKeywords && !textMode && t === 'insertText' && d.ins.length === 1 && !isWordCh(d.ins) && !d.del) upperLastWord(ta.selectionStart);
      ac.onInput(d.ins); sig.onInput(d.ins);
    }
  });
  ta.addEventListener('compositionstart', () => { composing = true; root.classList.add('ed-composing'); ac.close(); });
  ta.addEventListener('compositionend', () => { composing = false; root.classList.remove('ed-composing'); invalidate(); });
  ta.addEventListener('scroll', () => { syncScroll(); schedule(); if (ac.open) ac.position(); if (sig.open) sig.position(); });
  ta.addEventListener('focus', () => { root.classList.add('ed-focus'); updateCurLine(); });
  ta.addEventListener('blur', () => { root.classList.remove('ed-focus'); ac.close(); sig.hide(); updateCurLine(); });
  const maybeMoved = () => selectionMoved(false);
  ta.addEventListener('keyup', maybeMoved);
  ta.addEventListener('mouseup', maybeMoved);
  ta.addEventListener('select', maybeMoved);
  ta.addEventListener('mousedown', () => { ac.close(); sig.hide(); requestAnimationFrame(maybeMoved); });
  ta.addEventListener('mousemove', (e) => { if (e.buttons) maybeMoved(); else hoverTip(e); });
  ta.addEventListener('mouseleave', () => hideTip());
  const onSelChange = () => { if (document.activeElement === ta) maybeMoved(); };
  document.addEventListener('selectionchange', onSelChange);

  ta.addEventListener('dblclick', () => {
    const o = ta.selectionStart;
    if (o !== ta.selectionEnd && value.slice(ta.selectionStart, ta.selectionEnd).includes('\n')) return;
    let s = o, e2 = o;
    if (!isWordCh(value[o]) && !isWordCh(value[o - 1])) return;
    while (s > 0 && isWordCh(value[s - 1])) s--;
    e2 = Math.max(o, ta.selectionEnd);
    while (e2 < value.length && isWordCh(value[e2])) e2++;
    setSel(s, e2);
  });

  // ----- dicas (erros) -----
  let tipTimer = 0;
  function hideTip() { clearTimeout(tipTimer); tipTimer = 0; tip.hidden = true; }
  function hoverTip(e) {
    if (!errors.size) { if (!tip.hidden) hideTip(); return; }
    clearTimeout(tipTimer);
    const vr = view.getBoundingClientRect();
    const li = lineAtY(e.clientY - vr.top + ta.scrollTop);
    const msg = errors.get(li);
    const inText = !wrapOn ? (e.clientX - vr.left + ta.scrollLeft - padX) <= visualColumn(lines[li], lines[li].length, cfg.tabSize) * charW + 4 : true;
    if (msg == null || !inText) { tip.hidden = true; return; }
    tipTimer = setTimeout(() => {
      tip.textContent = msg;
      tip.hidden = false;
      const rr = root.getBoundingClientRect();
      tip.style.left = Math.max(2, Math.min(e.clientX - rr.left, rr.width - tip.offsetWidth - 4)) + 'px';
      tip.style.top = Math.min(rr.height - tip.offsetHeight - 2, e.clientY - rr.top + 18) + 'px';
    }, 350);
  }

  // ----- calha -----
  gutter.addEventListener('mousedown', (e) => {
    const g = e.target.closest('.ed-gl');
    if (!g) return;
    e.preventDefault();
    ta.focus({ preventScroll: true });
    const l = Number(g.dataset.l);
    const anchor = e.shiftKey ? ta.selectionStart : starts[l];
    const lineSel = (li) => (li >= lines.length - 1 ? [starts[li], value.length] : [starts[li], starts[li + 1]]);
    const [s0, e0] = lineSel(l);
    if (e.shiftKey) setSel(Math.min(anchor, s0), Math.max(ta.selectionEnd, e0));
    else setSel(s0, e0);
    const move = (ev) => {
      const li = lineAtY(ev.clientY - view.getBoundingClientRect().top + ta.scrollTop);
      const [s1, e1] = lineSel(li);
      setSel(Math.min(starts[l], s1), Math.max(lineSel(l)[1], e1));
    };
    const up = () => { removeEventListener('mousemove', move); removeEventListener('mouseup', up); };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  });

  // ----- arrastar e soltar texto -----
  let dragInternal = false;
  ta.addEventListener('dragstart', () => { dragInternal = true; });
  ta.addEventListener('dragend', () => { dragInternal = false; });
  ta.addEventListener('dragover', (e) => {
    if (readOnly || dragInternal || wrapOn || !e.dataTransfer?.types?.includes('text/plain')) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  ta.addEventListener('drop', (e) => {
    if (readOnly || dragInternal || wrapOn) return;
    const text = e.dataTransfer?.getData('text/plain');
    if (!text) return;
    e.preventDefault();
    const off = offsetAtPoint(e.clientX, e.clientY);
    ta.focus({ preventScroll: true });
    replaceRange(off, 0, text);
    ensureVisible(ta.selectionEnd);
  });

  // ----- zoom -----
  function setZoom(z, fromGlobal) {
    z = Math.max(ZOOMS[0], Math.min(ZOOMS[ZOOMS.length - 1], Math.round(Number(z) / 25) * 25 || 100));
    if (z === zoom && fromGlobal !== 'init') return;
    zoom = z;
    zoomSel.value = String(z);
    if (!fromGlobal) { globalZoom = z; for (const fn of zoomListeners) if (fn !== setZoomRef) fn(z, true); }
    layout();
    if (ac.open) ac.position();
  }
  const setZoomRef = (z, g) => setZoom(z, g);
  zoomListeners.add(setZoomRef);
  view.addEventListener('wheel', (e) => {
    if (!(e.ctrlKey || e.metaKey)) return;
    e.preventDefault();
    setZoom(zoom + (e.deltaY < 0 ? 25 : -25));
  }, { passive: false });

  // ----- teclado -----
  const dispatchCmd = (name) => {
    try {
      if (name === 'execute' && opts.onExecute) opts.onExecute();
      else opts.onCommand?.(name);
    } catch (err) { console.error(err); }
  };
  function goToLineDialog() {
    const inp = UI.numberInput(lineOf(ta.selectionStart) + 1, { min: 1, max: lines.length, autofocus: true, style: 'width:100%' });
    UI.showDialog({
      title: 'Ir Para Linha', width: 340, resizable: false,
      content: UI.h('div', { class: 'form' }, UI.h('label', { class: 'lbl' }, `Número da linha (1 - ${lines.length}):`), inp),
      buttons: [
        { text: 'OK', primary: true, onClick: () => { const n = Math.floor(Number(inp.value)); if (!(n >= 1 && n <= lines.length)) { throw new Error(`Digite um número de linha entre 1 e ${lines.length}.`); } api.goToLine(n); } },
        { text: 'Cancelar', cancel: true },
      ],
      onClose: () => ta.focus({ preventScroll: true }),
    });
  }
  function homeKey(shift) {
    const a = ta.selectionDirection === 'backward' ? ta.selectionStart : ta.selectionEnd;
    const li = lineOf(a), line = lines[li], first = /^[ \t]*/.exec(line)[0].length;
    const dest = a - starts[li] === first && first > 0 ? starts[li] : starts[li] + first;
    if (shift) { const anchor = ta.selectionDirection === 'backward' ? ta.selectionEnd : ta.selectionStart; setSel(Math.min(anchor, dest), Math.max(anchor, dest), dest < anchor ? 'backward' : 'forward'); }
    else setSel(dest);
    ensureVisible(dest);
  }
  function tabKey(shift) {
    const [a, b] = selRange();
    const [la, lb] = selLines();
    const multi = a !== b && (lb > la || (a <= starts[la] && b >= lineEndOff(lb)));
    if (shift) { outdentSelection(); return; }
    if (multi) { indentSelection(); return; }
    let ins = '\t';
    if (cfg.insertSpaces) { const li = lineOf(a); const vc = visualColumn(lines[li], a - starts[li], cfg.tabSize); ins = ' '.repeat(cfg.tabSize - (vc % cfg.tabSize)); }
    replaceRange(a, b - a, ins, { merge: null });
  }

  ta.addEventListener('keydown', (e) => {
    if (composing || e.isComposing) return;
    const k = e.key, kl = k.length === 1 ? k.toLowerCase() : k, mod = e.ctrlKey || e.metaKey, alt = e.altKey, sh = e.shiftKey;
    const done = () => { e.preventDefault(); e.stopPropagation(); };
    if (k === 'Control' || k === 'Shift' || k === 'Alt' || k === 'Meta') return; // só modificador: não interrompe o acorde Ctrl+K, Ctrl+C
    if (chordK) {
      const fresh = Date.now() - chordK < 2000;
      chordK = 0;
      if (fresh && mod && !alt && !sh && (kl === 'c' || kl === 'u')) { done(); if (kl === 'c') commentSelection(); else uncommentSelection(); return; }
    }
    if (ac.open) {
      if (k === 'ArrowDown') return done(), ac.move(1);
      if (k === 'ArrowUp') return done(), ac.move(-1);
      if (k === 'PageDown') return done(), ac.move(10);
      if (k === 'PageUp') return done(), ac.move(-10);
      if ((k === 'Enter' || k === 'Tab') && !mod && !alt && !sh) {
        // texto já digitado por inteiro e nenhuma navegação na lista: Enter/Tab fazem o seu trabalho normal
        const it = ac.items[ac.sel];
        if (it && !ac.navigated && ac.ctx && it.label.toLowerCase() === ac.ctx.prefix.toLowerCase() && !ac.ctx.quoted) ac.close();
        else return done(), ac.accept();
      }
      if (k === 'Escape') return done(), ac.close();
      if (k === 'Home' || k === 'End' && !mod) ac.close();
    } else if (sig.open && k === 'Escape') return done(), sig.hide();
    if (k === 'Escape' && findOpen) return done(), closeFind();
    if (mod && !alt && !textMode) {
      if (k === ' ' && !sh || kl === 'j' && !sh) { done(); ac.show(true); return; }
      if (k === ' ' && sh) { done(); sig.show(); return; }
      if (kl === 'r' && sh) { done(); api.refreshIntellisense(); return; }
      if (kl === 'k' && !sh && !readOnly) { done(); chordK = Date.now(); return; }
      if (kl === 'u' && sh) { done(); toUpperCase(); return; }
      if (kl === 'l' && sh) { done(); toLowerCase(); return; }
    }
    if (mod && !alt && !sh) {
      if (kl === 'f') return done(), openFind(false);
      if (kl === 'h') return done(), openFind(true);
      if (kl === 'g') return done(), goToLineDialog();
      if (kl === 'z') return done(), undo();
      if (kl === 'y') return done(), redo();
    }
    if (mod && !alt && sh && kl === 'z') return done(), redo();
    if (k === 'F3' && !mod && !alt) return done(), findStep(sh ? -1 : 1);
    if (readOnly) return;
    if (k === 'Tab' && !mod && !alt && !textMode) { done(); tabKey(sh); return; }
    if (k === 'Tab' && !mod && !alt && textMode && !sh) { done(); tabKey(false); return; }
    if (k === 'Home' && !mod && !alt) { done(); homeKey(sh); return; }
    if (alt && !mod && !sh && (k === 'ArrowUp' || k === 'ArrowDown')) { done(); moveLines(k === 'ArrowUp' ? -1 : 1); }
  });

  // ----- menu de contexto -----
  ta.addEventListener('contextmenu', (e) => {
    ac.close(); sig.hide();
    const hasSel = ta.selectionStart !== ta.selectionEnd;
    const qcmd = (text, name, shortcut, ic) => ((opts.onCommand || (name === 'execute' && opts.onExecute)) ? { text, icon: ic, shortcut, onClick: () => dispatchCmd(name) } : null);
    const items = [
      qcmd('Executar', 'execute', 'F5', 'execute'),
      qcmd('Analisar', 'parse', 'Ctrl+F5', 'parse'),
      qcmd('Exibir Plano de Execução Estimado', 'estimatedPlan', 'Ctrl+L', 'plan'),
      qcmd('Opções de Consulta...', 'queryOptions', '', 'properties'),
    ].filter(Boolean);
    if (items.length) items.push('-');
    items.push(
      { text: 'Recortar', icon: null, shortcut: 'Ctrl+X', disabled: readOnly || !hasSel, onClick: () => clipCopy(true) },
      { text: 'Copiar', icon: 'copy', shortcut: 'Ctrl+C', disabled: !hasSel, onClick: () => clipCopy(false) },
      { text: 'Colar', shortcut: 'Ctrl+V', disabled: readOnly, onClick: () => clipPaste() },
      { text: 'Selecionar Tudo', shortcut: 'Ctrl+A', onClick: () => { ta.focus(); selectAll(); } },
      '-',
    );
    if (!textMode) {
      items.push(
        { text: 'Inserir Trecho...', disabled: readOnly, submenu: () => SNIPPETS.map(([, label, code]) => ({ text: label, onClick: () => insertSnippet(code) })) },
        { text: 'Envolver com', disabled: readOnly, submenu: () => WRAPPERS.map(([label, fn]) => ({ text: label, onClick: () => wrapSelection(fn) })) },
        '-',
        { text: 'Comentar Seleção', icon: 'comment', shortcut: 'Ctrl+K, Ctrl+C', disabled: readOnly, onClick: commentSelection },
        { text: 'Remover Comentário da Seleção', icon: 'uncomment', shortcut: 'Ctrl+K, Ctrl+U', disabled: readOnly, onClick: uncommentSelection },
        { text: 'Aumentar Recuo', icon: 'indent', shortcut: 'Tab', disabled: readOnly, onClick: indentSelection },
        { text: 'Diminuir Recuo', icon: 'outdent', shortcut: 'Shift+Tab', disabled: readOnly, onClick: outdentSelection },
        { text: 'Formatar Seleção', disabled: readOnly, onClick: formatSelection },
        { text: 'Maiúsculas', shortcut: 'Ctrl+Shift+U', disabled: readOnly, onClick: toUpperCase },
        { text: 'Minúsculas', shortcut: 'Ctrl+Shift+L', disabled: readOnly, onClick: toLowerCase },
        { text: 'Duplicar Linha', disabled: readOnly, onClick: duplicateLine },
        { text: 'Excluir Linha', disabled: readOnly, onClick: deleteLine },
        '-',
        { text: 'Listar Membros', shortcut: 'Ctrl+J', disabled: readOnly || !server, onClick: () => ac.show(true) },
        { text: 'Informações de Parâmetro', shortcut: 'Ctrl+Shift+Espaço', disabled: readOnly, onClick: () => sig.show() },
        { text: 'Atualizar Cache Local', shortcut: 'Ctrl+Shift+R', disabled: !server, onClick: () => api.refreshIntellisense() },
        '-',
      );
    }
    items.push(
      { text: 'Localizar...', icon: 'find', shortcut: 'Ctrl+F', onClick: () => openFind(false) },
      { text: 'Substituir...', shortcut: 'Ctrl+H', disabled: readOnly, onClick: () => openFind(true) },
      { text: 'Ir Para Linha...', shortcut: 'Ctrl+G', onClick: goToLineDialog },
    );
    UI.contextMenu(e, items);
  });

  // ----- API pública -----
  function selectAll() { ta.focus({ preventScroll: true }); setSel(0, value.length); }
  function setValueInternal(text) {
    const nv = normNl(text);
    ta.value = nv;
    value = ta.value;
    rebuildLines();
    lineEnd = []; valid = 0;
    undoStack.length = 0; redoStack.length = 0;
    pairs = []; errors = new Map(); bracket = null;
    ta.setSelectionRange(0, 0);
    ta.scrollTop = 0; ta.scrollLeft = 0;
    lastDigits = 0;
    ac.close(); sig.hide();
    layout();
    if (findOpen) computeMatches(false);
    selectionMoved(true);
  }
  function applySettings(s) {
    if (!s || typeof s !== 'object') return;
    for (const [key, v] of Object.entries(s)) if (v !== undefined) cfg[key] = v;
    rebuildLines();
    lastDigits = 0;
    layout();
    selectionMoved(true);
    if (!cfg.intellisense) { ac.close(); sig.hide(); }
  }
  const api = {
    getValue: () => value,
    setValue: setValueInternal,
    getSelectionText: () => value.slice(ta.selectionStart, ta.selectionEnd),
    getSelectionRange: () => ({ start: ta.selectionStart, end: ta.selectionEnd, startLine: lineOf(ta.selectionStart) + 1 }),
    setSelection(start, end = start) { setSel(start, end); ensureVisible(Math.max(0, Math.min(end, value.length))); },
    selectLine(n) {
      const li = Math.max(0, Math.min(lines.length - 1, Math.floor(Number(n) || 1) - 1));
      ta.focus({ preventScroll: true });
      setSel(starts[li], lineEndOff(li));
      ensureVisible(starts[li], !isVisibleLine(li));
    },
    goToLine(n) {
      const li = Math.max(0, Math.min(lines.length - 1, Math.floor(Number(n) || 1) - 1));
      ta.focus({ preventScroll: true });
      setSel(starts[li]);
      ensureVisible(starts[li], !isVisibleLine(li));
    },
    getCursor() { const p = lineColAt(ta.selectionDirection === 'backward' ? ta.selectionStart : ta.selectionEnd); return { line: p.line, col: p.col }; },
    getLineCount: () => lines.length,
    insertText, replaceSelection,
    focus() { ta.focus({ preventScroll: true }); },
    setReadOnly(b) { readOnly = !!b; ta.readOnly = readOnly; root.classList.toggle('ed-readonly', readOnly); if (readOnly) { ac.close(); sig.hide(); } },
    setServer(s, db = '') { server = s || null; curDb = db || ''; ac.close(); sig.hide(); },
    setDatabase(db) { curDb = db || ''; ac.close(); },
    find: () => openFind(false),
    replace: () => openFind(true),
    findNext: () => findStep(1),
    findPrevious: () => findStep(-1),
    commentSelection, uncommentSelection, indentSelection, outdentSelection, toUpperCase, toLowerCase,
    formatSelection, duplicateLine, deleteLine, moveLinesUp: () => moveLines(-1), moveLinesDown: () => moveLines(1),
    insertSnippet,
    listMembers: () => ac.show(true),
    parameterInfo: () => sig.show(),
    goToLineDialog,
    setErrorMarkers(list) {
      const m = new Map();
      for (const it of list || []) {
        const l = Math.floor(Number(it.line)) - 1;
        if (!(l >= 0 && l < lines.length)) continue;
        m.set(l, m.has(l) ? m.get(l) + '\n' + it.message : String(it.message ?? ''));
      }
      errors = m;
      invalidate();
    },
    clearErrorMarkers() { if (errors.size) { errors = new Map(); invalidate(); } },
    applySettings,
    undo, redo, selectAll,
    refreshIntellisense() {
      if (!server) return Promise.resolve();
      clearCaches(server);
      const c = currentCache();
      return Promise.allSettled([c.databases(), c.objects('')]).then(() => { UI.toast?.('Cache local do IntelliSense atualizado.', 'ok', 2000); });
    },
    el: root,
    destroy() {
      if (destroyed) return;
      destroyed = true;
      cancelAnimationFrame(raf); cancelAnimationFrame(curTimer);
      clearTimeout(findTimer); clearTimeout(tipTimer);
      document.removeEventListener('selectionchange', onSelChange);
      zoomListeners.delete(setZoomRef);
      ro?.disconnect();
      for (const off of offs) { try { off?.(); } catch { /* sem efeito */ } }
      root.remove();
    },
  };

  // ----- inicialização -----
  const offs = [];
  offs.push(studio.on?.('settings-changed', (s) => { if (s?.editor) applySettings(s.editor); }));
  offs.push(studio.on?.('objects-changed', (p) => { if (p && server && (!p.server || p.server === server)) clearCaches(server); }));
  const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(() => { if (!destroyed) layout(); }) : null;
  ro?.observe(view);
  ta.readOnly = readOnly;
  zoom = globalZoom;
  zoomSel.value = String(zoom);
  if (opts.zoomControl === false) foot.hidden = true;
  if (opts.value) { ta.value = normNl(opts.value); value = ta.value; }
  rebuildLines();
  lastDigits = 0;
  layout();
  selectionMoved(true);
  return api;
}
