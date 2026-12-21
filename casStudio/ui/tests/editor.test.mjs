// Testes das partes puras de editor.js (sem DOM): node casStudio/ui/tests/run.mjs
import assert from 'node:assert/strict';
import {
  tokenize, splitBatches, formatSql, parseSources, resolveQualifier, completionContext, matchScore, filterCompletions,
  signatureAt, splitSignature, declaredVariables, statementRange, unquoteIdent, buildFindRegex, findAll, replaceAllIn,
  expandReplacement, toggleLineComments, shiftLines, diffRange, visualColumn, lineOfOffset, quoteIfNeeded, keywordCase,
  SchemaCache, indentLines, WRAPPERS, SNIPPETS, BUILTIN_SIGNATURES,
} from '../js/editor.js';

const kinds = (sql) => tokenize(sql).map((t) => `${t.type}:${t.text}`);
const types = (sql) => tokenize(sql).map((t) => t.type);

// ---------------------------------------------------------------- tokenize
export function tokenize_strings() {
  assert.deepEqual(kinds("'it''s ok'"), ["string:'it''s ok'"]);
  assert.deepEqual(kinds("N'abc' + n'x'"), ["string:N'abc'", 'operator:+', "string:n'x'"]);
  assert.deepEqual(kinds("SELECT 'a\nb'"), ['keyword:SELECT', "string:'a\nb'"]); // string multilinha
  assert.deepEqual(kinds("'não fechada"), ["string:'não fechada"]);
}
export function tokenize_comments() {
  assert.deepEqual(kinds('a -- x\nb'), ['identifier:a', 'comment:-- x', 'identifier:b']);
  assert.deepEqual(kinds('/* a /* b */ c */ x'), ['comment:/* a /* b */ c */', 'identifier:x']); // aninhado
  assert.deepEqual(kinds('/* aberto\nSELECT 1'), ['comment:/* aberto\nSELECT 1']);
  assert.deepEqual(kinds("SELECT '-- não é comentário'"), ['keyword:SELECT', "string:'-- não é comentário'"]);
}
export function tokenize_identifiers() {
  assert.deepEqual(kinds('[a]]b]'), ['identifier:[a]]b]']);
  assert.deepEqual(kinds('[dbo].[Tabela 1]'), ['identifier:[dbo]', 'punct:.', 'identifier:[Tabela 1]']);
  assert.deepEqual(kinds('"col ""x"""'), ['identifier:"col ""x"""']);
  assert.deepEqual(kinds('[sem fechar\nSELECT'), ['identifier:[sem fechar', 'keyword:SELECT']); // [ esquecido não engole o arquivo
  assert.deepEqual(kinds('#tmp ##g'), ['identifier:#tmp', 'identifier:##g']);
  assert.deepEqual(kinds('açaí_1'), ['identifier:açaí_1']);
}
export function tokenize_numbers_and_vars() {
  assert.deepEqual(kinds('1.5e3 0x0A 42 .5 1e-2'), ['number:1.5e3', 'number:0x0A', 'number:42', 'number:.5', 'number:1e-2']);
  assert.deepEqual(kinds('@x @@ROWCOUNT @a_1'), ['variable:@x', 'variable:@@ROWCOUNT', 'variable:@a_1']);
  assert.deepEqual(kinds('$12.50'), ['number:$12.50']);
  assert.deepEqual(kinds('t.col1'), ['identifier:t', 'punct:.', 'identifier:col1']); // 1 após ponto não vira .5
  assert.deepEqual(kinds('x.5'), ['identifier:x', 'punct:.', 'number:5']);
}
export function tokenize_classes() {
  assert.deepEqual(types('SELECT COUNT(*) FROM t'), ['keyword', 'function', 'punct', 'operator', 'punct', 'keyword', 'identifier']);
  assert.deepEqual(types('CAST(a AS int)'), ['function', 'punct', 'identifier', 'keyword', 'datatype', 'punct']);
  assert.equal(tokenize('count')[0].type, 'identifier'); // função só com "("
  assert.equal(tokenize('LEFT JOIN')[0].type, 'keyword');
  assert.equal(tokenize('LEFT(a,1)')[0].type, 'function');
  assert.equal(tokenize('sp_who')[0].type, 'sysproc');
  assert.equal(tokenize('CURRENT_TIMESTAMP')[0].type, 'function');
  assert.deepEqual(types('a<>b >= c'), ['identifier', 'operator', 'identifier', 'operator', 'identifier']);
}
export function funcoes_sql2025() {
  for (const f of ['REGEXP_LIKE', 'BASE64_ENCODE', 'UNISTR', 'EDIT_DISTANCE', 'JARO_WINKLER_SIMILARITY', 'JSON_OBJECTAGG', 'PRODUCT', 'VECTOR_DISTANCE', 'VECTORPROPERTY']) {
    assert.equal(tokenize(`${f}(x)`)[0].type, 'function', f);
    assert.ok(BUILTIN_SIGNATURES[f].startsWith(`${f}(`), f);
  }
  assert.equal(tokenize('CURRENT_DATE')[0].type, 'function');
}
export function tokenize_go_and_sqlcmd() {
  assert.deepEqual(types('SELECT 1\nGO\nSELECT 2'), ['keyword', 'number', 'batch', 'keyword', 'number']);
  assert.equal(tokenize('SELECT go FROM t')[1].type, 'identifier');
  assert.equal(tokenize('x GO')[1].type, 'identifier'); // GO precisa estar sozinho na linha
  assert.equal(tokenize('  go 5 -- ok')[0].type, 'batch');
  assert.equal(tokenize(':setvar A 1')[0].type, 'sqlcmd');
  assert.equal(tokenize('a::b')[1].text, '::');
}
export function tokenize_start_offsets() {
  const sql = "SELECT [a]]b], N'x' /* c */ FROM t -- z";
  for (const t of tokenize(sql)) assert.equal(sql.slice(t.start, t.start + t.text.length), t.text);
}

// ---------------------------------------------------------------- splitBatches
export function splitBatches_basic() {
  const b = splitBatches('SELECT 1\nGO\nSELECT 2\nGO 3\nSELECT 3');
  assert.deepEqual(b.map((x) => [x.text.trim(), x.startLine, x.repeat]), [['SELECT 1', 1, 1], ['SELECT 2', 3, 3], ['SELECT 3', 5, 1]]);
}
export function splitBatches_ignores_go_in_strings_and_comments() {
  const sql = "SELECT 'a\nGO\nb'\n/*\nGO\n*/\nGO\nSELECT 9";
  const b = splitBatches(sql);
  assert.equal(b.length, 2);
  assert.equal(b[0].startLine, 1);
  assert.ok(b[0].text.includes("'a\nGO\nb'"));
  assert.equal(b[1].startLine, 8);
  assert.equal(b[1].text.trim(), 'SELECT 9');
}
export function splitBatches_empty_and_edge() {
  assert.deepEqual(splitBatches(''), []);
  assert.deepEqual(splitBatches('GO\nGO\n  \n'), []);
  assert.deepEqual(splitBatches('SELECT 1').map((x) => x.repeat), [1]);
  assert.equal(splitBatches('SELECT 1 GO').length, 1);          // GO na mesma linha não separa
  assert.equal(splitBatches('SELECT 1\n  GO  \nSELECT 2').length, 2);
  assert.equal(splitBatches('SELECT 1\nGO 0\nSELECT 2')[1].repeat, 1);
  assert.equal(splitBatches('SELECT 1\r\nGO\r\nSELECT 2').length, 2);
  assert.equal(splitBatches('SELECT 1\nGO -- fim\nSELECT 2').length, 2);
}
export function splitBatches_startLine_counts_blank_lines() {
  const b = splitBatches('\n\nSELECT 1\nGO\n\nSELECT 2\n');
  assert.equal(b[0].startLine, 1); // o texto do lote começa na linha 1 (as linhas em branco fazem parte do texto)
  assert.equal(b[0].text.split('\n').length - 1 + b[0].startLine, 4); // próxima linha após o lote = a do GO
  assert.equal(b[1].startLine, 5);
  const lines = '\n\nSELECT 1\nGO\n\nSELECT 2\n'.split('\n');
  assert.equal(lines[b[1].startLine - 1 + 1], 'SELECT 2');
}

// ---------------------------------------------------------------- formatSql
const F = (s) => formatSql(s);
export function formatSql_breaks_clauses() {
  assert.equal(F('select a,b from t where x=1 order by a'), 'SELECT a, b\nFROM t\nWHERE x=1\nORDER BY a');
  assert.equal(F('select * from a inner join b on a.id=b.id left join c on c.id=a.id'),
    'SELECT *\nFROM a\nINNER JOIN b ON a.id=b.id\nLEFT JOIN c ON c.id=a.id');
  assert.equal(F('select a from t where a=1 and b=2 or c=3'), 'SELECT a\nFROM t\nWHERE a=1\n    AND b=2\n    OR c=3');
  assert.equal(F('select a, count(*) from t group by a having count(*)>1'), 'SELECT a, count(*)\nFROM t\nGROUP BY a\nHAVING count(*)>1');
}
export function formatSql_between_and_case() {
  assert.equal(F('select 1 from t where a between 1 and 2 and b=3'), 'SELECT 1\nFROM t\nWHERE a BETWEEN 1 AND 2\n    AND b=3');
  assert.equal(F('select case when a=1 and b=2 then 1 end from t'), 'SELECT CASE WHEN a=1 AND b=2 THEN 1 END\nFROM t');
}
export function formatSql_keeps_literals_comments_and_unions() {
  assert.equal(F("select 'from where' as x -- from\nfrom t"), "SELECT 'from where' AS x -- from\nFROM t");
  assert.equal(F('select 1 union all select 2'), 'SELECT 1\nUNION ALL\nSELECT 2');
  assert.equal(F('select a from (select b from t) x where 1=1'), 'SELECT a\nFROM (SELECT b\n    FROM t) x\nWHERE 1=1');
  assert.equal(F('delete from t where a=1'), 'DELETE FROM t\nWHERE a=1');
}
export function formatSql_is_idempotent() {
  const cases = [
    'select a,b from t where x=1 order by a',
    'select * from a inner join b on a.id=b.id where a.x=1 and b.y=2',
    'select a from (select b from t) x where 1=1',
    "select 'x' -- c\nfrom t /* b */ where a between 1 and 2 and c=3",
    'select 1 union all select 2',
    'select case when a=1 then 2 else 3 end as k, count(*) from t group by k',
    'insert into t (a,b) values (1,2)\nGO\nselect * from t',
    '  select a\n  from t',
    '',
  ];
  for (const c of cases) { const once = F(c); assert.equal(F(once), once, 'não idempotente: ' + JSON.stringify(c)); }
}
export function formatSql_preserves_blank_lines_and_go() {
  assert.equal(F('select 1\n\nselect 2'), 'SELECT 1\n\nSELECT 2');
  assert.equal(F('select 1\nGO\nselect 2'), 'SELECT 1\nGO\nSELECT 2');
  assert.equal(F('   '), '   ');
}

// ---------------------------------------------------------------- aliases (IntelliSense)
export function parseSources_aliases() {
  const s = parseSources('SELECT * FROM dbo.Orders o JOIN [my db].dbo.Cust AS c ON o.id = c.id, Item i WHERE 1=1');
  assert.deepEqual(s.map((x) => [x.alias, x.db, x.schema, x.name]), [
    ['o', undefined, 'dbo', 'Orders'], ['c', 'my db', 'dbo', 'Cust'], ['i', undefined, undefined, 'Item'],
  ]);
}
export function parseSources_without_alias_and_hints() {
  const s = parseSources('SELECT 1 FROM dbo.T WITH (NOLOCK) WHERE x IN (SELECT y FROM U u2)');
  assert.deepEqual(s.map((x) => x.alias), ['T', 'u2']);
}
export function parseSources_update_insert_merge() {
  assert.deepEqual(parseSources('UPDATE t SET a = 1 FROM dbo.Tab t JOIN B ON 1=1').map((x) => x.alias), ['t', 't', 'B']);
  assert.equal(parseSources('INSERT INTO dbo.Dest (a) SELECT a FROM Src').length, 2);
  assert.deepEqual(parseSources('MERGE INTO A AS tgt USING B AS src ON 1=1').map((x) => x.alias), ['tgt', 'src']);
}
export function parseSources_derived_and_cte() {
  const s = parseSources('WITH cte(a, b) AS (SELECT 1, 2) SELECT * FROM cte JOIN (SELECT id, name AS nm, COUNT(*) cnt, x.y FROM z x) d ON 1=1');
  const cte = s.find((x) => x.cte), d = s.find((x) => x.alias === 'd');
  assert.deepEqual(cte.cols, ['a', 'b']);
  assert.deepEqual(d.cols, ['id', 'nm', 'cnt', 'y']);
  assert.equal(d.derived, true);
}
export function parseSources_cte_without_column_list() {
  const s = parseSources('WITH a AS (SELECT p, q AS r FROM t), b AS (SELECT 1 AS one) SELECT * FROM a');
  assert.deepEqual(s.filter((x) => x.cte).map((x) => [x.alias, x.cols]), [['a', ['p', 'r']], ['b', ['one']]]);
}
export function parseSources_ignores_incomplete_qualified_name() {
  assert.deepEqual(parseSources('SELECT * FROM dbo.'), []);
  assert.deepEqual(parseSources('SELECT * FROM db.dbo. WHERE 1=1').map((x) => x.alias), []);
  assert.deepEqual(parseSources('SELECT * FROM dbo.T x JOIN s.').map((x) => x.alias), ['x']);
}
export function parseSources_ignores_options_with() {
  assert.deepEqual(parseSources('SELECT * FROM t OPTION (MAXDOP 1)').map((x) => x.alias), ['t']);
}
export function resolveQualifier_prefers_alias_then_table_name() {
  const src = parseSources('SELECT * FROM dbo.Orders o JOIN dbo.Cust c ON 1=1');
  assert.equal(resolveQualifier(['o'], src).source.name, 'Orders');
  assert.equal(resolveQualifier(['O'], src).source.name, 'Orders'); // sem diferenciar maiúsculas
  assert.equal(resolveQualifier(['Cust'], parseSources('SELECT * FROM Cust')).source.name, 'Cust');
  assert.equal(resolveQualifier(['dbo'], src).kind, 'name');
  assert.equal(resolveQualifier(['a', 'b'], src).kind, 'name');
}
export function resolveQualifier_same_alias_picks_nearest() {
  const sql = 'SELECT (SELECT 1 FROM A x), 2 FROM B x';
  const src = parseSources(sql);
  assert.equal(resolveQualifier(['x'], src, sql.indexOf('FROM A')).source.name, 'A');
  assert.equal(resolveQualifier(['x'], src, sql.length).source.name, 'B');
}

// ---------------------------------------------------------------- contexto de conclusão
export function completionContext_member() {
  const sql = 'SELECT o. FROM dbo.Orders o';
  assert.deepEqual(pick(completionContext(sql, 9)), { kind: 'member', prefix: '', qualifier: ['o'] });
  assert.deepEqual(pick(completionContext('select * from dbo.Or', 20)), { kind: 'member', prefix: 'Or', qualifier: ['dbo'] });
  assert.deepEqual(pick(completionContext('select * from [My DB].dbo.', 26)), { kind: 'member', prefix: '', qualifier: ['My DB', 'dbo'] });
  assert.deepEqual(pick(completionContext('select * from db..', 18)), { kind: 'member', prefix: '', qualifier: ['db', ''] });
  assert.equal(completionContext('select t.[Na', 12).quoted, true);
}
function pick(c) { return { kind: c.kind, prefix: c.prefix, qualifier: c.qualifier }; }
export function completionContext_kinds() {
  assert.equal(completionContext('select * from ', 14).kind, 'object');
  assert.equal(completionContext('select * from ', 14).objKind, 'source');
  assert.equal(completionContext('exec ', 5).objKind, 'proc');
  assert.equal(completionContext('use ', 4).kind, 'database');
  assert.equal(completionContext('select @a', 9).kind, 'variable');
  assert.equal(completionContext('select ', 7).kind, 'general');
  assert.equal(completionContext('select * from a, ', 16).kind, 'object');
  assert.equal(completionContext('select a, ', 10).kind, 'general');
  assert.equal(completionContext('select 1\ngo\nselect ', 19).kind, 'general');
}
export function completionContext_null_inside_string_or_comment() {
  assert.equal(completionContext("select 'ab", 10), null);
  assert.equal(completionContext("select 'ab' ", 12) === null, false);
  assert.equal(completionContext('select 1 -- xx', 14), null);
  assert.equal(completionContext('select /* xx', 12), null);
  assert.equal(completionContext('select /* xx */ ', 16) === null, false);
}
export function completionContext_range_covers_prefix() {
  const c = completionContext('select * from dbo.Or', 20);
  assert.equal('select * from dbo.Or'.slice(c.start, c.end), 'Or');
  const d = completionContext('select * from [dbo].[Or', 23);
  assert.equal('select * from [dbo].[Or'.slice(d.start, d.end), '[Or');
}
export function statementRange_splits_on_semicolon_and_go() {
  const sql = 'select 1; select 2 from t\nGO\nselect 3';
  const [a, b] = statementRange(sql, sql.indexOf('from'));
  assert.equal(sql.slice(a, b).trim(), 'select 2 from t');
  const [c, d] = statementRange(sql, sql.length);
  assert.equal(sql.slice(c, d).trim(), 'select 3');
}
export function matchScore_and_filter() {
  assert.equal(matchScore('Orders', 'ord'), 0);
  assert.ok(matchScore('Sales_Orders', 'ord') > 0 && matchScore('Sales_Orders', 'ord') < 2);
  assert.equal(matchScore('CustomerName', 'cn'), 2); // subsequência
  assert.equal(matchScore('abc', 'xyz'), null);
  const items = [{ label: 'Sales_Orders' }, { label: 'Orders' }, { label: 'OrderLines' }, { label: 'Other' }, { label: 'CustName' }];
  assert.deepEqual(filterCompletions(items, 'ord').map((x) => x.label), ['OrderLines', 'Orders', 'Sales_Orders']);
  assert.deepEqual(filterCompletions(items, 'cn').map((x) => x.label), ['CustName']);
  assert.equal(filterCompletions(items, '').length, 5);
  assert.deepEqual(filterCompletions([{ label: 'b', sortRank: 1 }, { label: 'a', sortRank: 2 }, { label: 'c', sortRank: 0 }], '').map((x) => x.label), ['c', 'b', 'a']);
}

// ---------------------------------------------------------------- parâmetros, variáveis, util
export function signatureAt_functions_and_exec() {
  assert.deepEqual(signatureAt('SELECT DATEADD(day, 1, ', 23), { parts: ['DATEADD'], arg: 2, exec: false });
  assert.equal(signatureAt('SELECT DATEADD(day, 1, x) + ', 28), null);
  assert.deepEqual(signatureAt('SELECT ISNULL(LEFT(a, ', 22), { parts: ['LEFT'], arg: 1, exec: false });
  assert.deepEqual(signatureAt('SELECT dbo.fn(1, ', 17), { parts: ['dbo', 'fn'], arg: 1, exec: false });
  assert.deepEqual(signatureAt('EXEC dbo.MyProc @a = 1, ', 24), { parts: ['dbo', 'MyProc'], arg: 1, exec: true });
  assert.equal(signatureAt("SELECT FOO('a,", 14), null);
  assert.equal(signatureAt('SELECT 1', 8), null);
}
export function splitSignature_params() {
  assert.deepEqual(splitSignature('DATEADD(parte, número, data)'), { head: 'DATEADD', params: ['parte', 'número', 'data'], tail: ')' });
  assert.deepEqual(splitSignature('CONVERT(tipo, expressão [, estilo])').params, ['tipo', 'expressão [, estilo]']);
  assert.deepEqual(splitSignature('GETDATE()').params, []);
}
export function declaredVariables_types() {
  const v = declaredVariables("DECLARE @a int, @b NVARCHAR(10) = 'x', @c DECIMAL(18,2); SELECT @a, @zz");
  assert.deepEqual(v, [
    { name: '@a', type: 'int' }, { name: '@b', type: 'NVARCHAR(10)' }, { name: '@c', type: 'DECIMAL(18,2)' }, { name: '@zz', type: '' },
  ]);
  assert.deepEqual(declaredVariables('CREATE PROC p @id INT, @nm VARCHAR(5) AS SELECT @id').map((x) => x.type), ['INT', 'VARCHAR(5)']);
  assert.deepEqual(declaredVariables('SELECT @@ROWCOUNT'), []);
}
export function ident_helpers() {
  assert.equal(unquoteIdent('[a]]b]'), 'a]b');
  assert.equal(unquoteIdent('"a""b"'), 'a"b');
  assert.equal(unquoteIdent('abc'), 'abc');
  assert.equal(quoteIfNeeded('Orders'), 'Orders');
  assert.equal(quoteIfNeeded('My Table'), '[My Table]');
  assert.equal(quoteIfNeeded('select'), '[select]');
  assert.equal(quoteIfNeeded('1abc'), '[1abc]');
  assert.equal(keywordCase('SELECT', 'sel', false), 'select');
  assert.equal(keywordCase('SELECT', 'Sel', false), 'SELECT');
  assert.equal(keywordCase('SELECT', 'sel', true), 'SELECT');
}

// ---------------------------------------------------------------- localizar/substituir
export function find_options() {
  const v = 'Foo foo FOOD food';
  const n = (o) => findAll(v, buildFindRegex('foo', o).re).length;
  assert.equal(n({}), 4);
  assert.equal(n({ matchCase: true }), 2);
  assert.equal(n({ wholeWord: true }), 2);
  assert.equal(n({ wholeWord: true, matchCase: true }), 1);
  assert.equal(findAll('a.b axb', buildFindRegex('a.b', {}).re).length, 1);           // literal: ponto não é curinga
  assert.equal(findAll('a.b axb', buildFindRegex('a.b', { regex: true }).re).length, 2);
  assert.equal(buildFindRegex('(', { regex: true }).re, null);
  assert.ok(buildFindRegex('(', { regex: true }).error);
  assert.equal(buildFindRegex('', {}).re, null);
}
export function find_whole_word_with_accents_and_range() {
  assert.equal(findAll('ação  ações', buildFindRegex('ação', { wholeWord: true }).re).length, 1);
  assert.deepEqual(findAll('aaa', buildFindRegex('a', {}).re, { from: 1, to: 2 }).map((x) => x.s), [1]);
  assert.equal(findAll('abc', buildFindRegex('^', { regex: true }).re).length, 0); // vazias ignoradas
}
export function replace_all_and_expansion() {
  assert.deepEqual(replaceAllIn('abc ABC', buildFindRegex('b', {}).re, 'X'), { text: 'aXc AXC', count: 2 });
  assert.deepEqual(replaceAllIn('a1 b22', buildFindRegex('(\\w)(\\d+)', { regex: true }).re, '$2$1', { regex: true }), { text: '1a 22b', count: 2 });
  assert.equal(replaceAllIn('a.b', buildFindRegex('.', {}).re, '$1').text, 'a$1b');           // literal: $ não expande
  assert.equal(replaceAllIn('x', buildFindRegex('x', { regex: true }).re, 'a\\nb', { regex: true }).text, 'a\nb');
  assert.equal(replaceAllIn('abcdef', buildFindRegex('c', {}).re, '-', { from: 1, to: 4 }).text, 'bd'.replace('d', '-d'));
  assert.equal(expandReplacement(/(?<n>a)/.exec('a'), '[$<n>$&$$]'), '[aa$]');
  assert.equal(replaceAllIn('aaa', buildFindRegex('a*', { regex: true }).re, 'b', { regex: true }).text, 'bb'); // vazias entram só no replace
}

// ---------------------------------------------------------------- edição pura
export function comment_toggle_and_indent() {
  assert.equal(toggleLineComments('a\n  b\n\nc', 'comment'), '-- a\n--   b\n\n-- c');
  assert.equal(toggleLineComments('-- a\n--   b\n\n-- c', 'uncomment'), 'a\n  b\n\nc');
  assert.equal(toggleLineComments('-- a\n  -- b', 'toggle'), 'a\n  b');
  assert.equal(toggleLineComments('a\n-- b', 'toggle'), '-- a\n-- -- b');
  assert.equal(toggleLineComments('  x\n    y', 'comment'), '  -- x\n  --   y');
  assert.equal(shiftLines('a\n\nb', '    ', 1), '    a\n\n    b');
  assert.equal(shiftLines('    a\n  b\n\tc\nd', '    ', -1, 4), 'a\nb\nc\nd');
  assert.equal(indentLines('a\n\nb', '  '), '  a\n\n  b');
}
export function diff_visual_and_lines() {
  assert.deepEqual(diffRange('hello world', 'hello brave world'), { pos: 6, del: '', ins: 'brave ' });
  assert.deepEqual(diffRange('abc', 'abc'), { pos: 3, del: '', ins: '' });
  assert.deepEqual(diffRange('abcdef', 'abXef'), { pos: 2, del: 'cd', ins: 'X' });
  assert.deepEqual(diffRange('aa', 'aaa', 1), { pos: 1, del: '', ins: 'a' }); // dica = posição do cursor
  assert.equal(visualColumn('\tab', 3, 4), 6);
  assert.equal(visualColumn('a\tb', 2, 4), 4);
  assert.equal(lineOfOffset([0, 4, 9], 0), 0);
  assert.equal(lineOfOffset([0, 4, 9], 4), 1);
  assert.equal(lineOfOffset([0, 4, 9], 100), 2);
}
export function wrappers_and_snippets() {
  assert.equal(WRAPPERS.find((w) => w[0] === 'BEGIN / END')[1]('SELECT 1', '    '), 'BEGIN\n    SELECT 1\nEND');
  assert.ok(WRAPPERS.find((w) => w[0] === 'TRY / CATCH')[1]('x', '  ').includes('BEGIN CATCH'));
  for (const [name, , code] of SNIPPETS) assert.ok(code.includes('$0'), 'trecho sem $0: ' + name);
  assert.equal(SNIPPETS.length, 14);
  assert.deepEqual(splitBatches(SNIPPETS.find((s) => s[0] === 'begin tran')[2].replace('$0', 'SELECT 1')).length, 1);
}

// ---------------------------------------------------------------- cache de esquema
export async function schemaCache_memoizes_and_recovers() {
  const calls = [];
  let fail = true;
  const c = new SchemaCache(async (sql, db) => {
    calls.push(sql);
    if (/sys\.databases/.test(sql)) { if (fail) throw new Error('falhou'); return [{ name: 'master' }, { name: 'app' }]; }
    if (/sys\.columns/.test(sql)) return [{ nm: 'id', ty: 'int', ml: '4', pr: '10', sc: '0', nl: '0', idn: '1' }, { nm: 'name', ty: 'nvarchar', ml: '200', pr: '0', sc: '0', nl: '1', idn: '0' }];
    if (/sys\.all_objects/.test(sql)) return [{ sch: 'dbo', nm: 'Orders', ty: 'U ' }, { sch: 'sys', nm: 'objects', ty: 'V ' }];
    if (/sys\.schemas/.test(sql)) return [{ name: 'dbo' }, { name: 'sys' }];
    return [];
  });
  await assert.rejects(c.databases());
  fail = false;
  assert.deepEqual(await c.databases(), ['master', 'app']); // erro não fica em cache
  await c.databases();
  assert.equal(calls.filter((s) => /sys\.databases/.test(s)).length, 2);
  const o = await c.objects('');
  assert.deepEqual(o.objects.map((x) => [x.schema, x.name, x.type, x.system]), [['dbo', 'Orders', 'U', false], ['sys', 'objects', 'V', true]]);
  await c.objects('');
  assert.equal(calls.filter((s) => /FROM sys\.schemas s/i.test(s) || /sys\.all_objects/.test(s)).length, 1);
  const cols = await c.columns('', 'dbo', 'Orders');
  assert.deepEqual(cols, [{ name: 'id', type: 'int', nullable: false, identity: true }, { name: 'name', type: 'nvarchar(100)', nullable: true, identity: false }]);
  assert.ok(calls.some((s) => s.includes("o.name = N'Orders' AND s.name = N'dbo'")));
  await c.columns('', 'dbo', 'Orders');
  assert.equal(calls.filter((s) => /sys\.columns/.test(s)).length, 1);
  c.clear();
  assert.equal(c.peekObjects(''), null);
  await c.columns('Other DB', 'dbo', "O'x");
  assert.ok(calls.some((s) => s.includes("o.name = N'O''x'") && s.includes('[Other DB].sys.columns')));
}
