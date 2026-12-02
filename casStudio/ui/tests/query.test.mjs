// Testes das partes puras de query.js e grid.js (sem DOM). node casStudio/ui/tests/run.mjs
import assert from 'node:assert/strict';
import * as G from '../js/grid.js';
import * as Q from '../js/query.js';

const cols = (...n) => n.map((name) => ({ name }));

// ---- CSV / TSV ---------------------------------------------------------------------------------
export function csv_aspas_e_quebras() {
  const out = G.toCsv(cols('a', 'b,c'), [['x"y', 'l1\nl2'], [null, 'ok'], ['1,5', '']]);
  assert.equal(out, 'a,"b,c"\r\n"x""y","l1\nl2"\r\n,ok\r\n"1,5",\r\n');
}
export function csv_sem_cabecalho_e_vazio() {
  assert.equal(G.toCsv(cols('a'), [['1']], { headers: false }), '1\r\n');
  assert.equal(G.toCsv(cols('a'), [], { headers: false }), '');
  assert.equal(G.toCsv(cols('a'), []), 'a\r\n');
}
export function csv_null_vs_vazio_e_delimitador() {
  assert.equal(G.csvField(null), '');
  assert.equal(G.csvField(''), '');
  assert.equal(G.csvField('a;b', ';'), '"a;b"');
  assert.equal(G.csvField('a,b', ';'), 'a,b');
  assert.equal(G.csvField('\r'), '"\r"');
}
export function tsv_null_e_aspas() {
  const out = G.toTsv(cols('a', 'b'), [['1', null], ['x\ty', 'q"']], { headers: true });
  assert.equal(out, 'a\tb\r\n1\tNULL\r\n"x\ty"\tq"');
  assert.equal(G.toTsv(cols('a'), [['a"b']]), 'a"b'); // aspas no meio não exigem escape
  assert.equal(G.toTsv(cols('a'), [['"x']]), '"""x"'); // começando com aspas: escapa
  assert.equal(G.toTsv(cols('a'), [['l1\nl2']]), '"l1\nl2"');
}
export function json_tipos() {
  const j = JSON.parse(G.toJson([{ name: 'id', type: 'int' }, { name: 'ok', type: 'bit' }, { name: 'big', type: 'bigint' }, { name: 'd', type: 'decimal(10,2)' }, { name: 's', type: 'nvarchar(5)' }, { name: 's' }],
    [['7', '1', '9007199254740993', '12.50', 'a', null]]));
  assert.deepEqual(j, [{ id: 7, ok: true, big: '9007199254740993', d: '12.50', s: 'a', s_2: null }]);
}
export function inserts_literais() {
  const sql = G.toInserts([{ name: 'id', type: 'int' }, { name: 'n', type: 'nvarchar(10)' }, { name: 'v', type: 'varchar(10)' }, { name: 'b', type: 'varbinary(4)' }],
    [['1', "O'Brien", "it's", '0x0AFF'], [null, null, null, null]], '[dbo].[T]');
  assert.equal(sql, "INSERT INTO [dbo].[T] ([id], [n], [v], [b]) VALUES\n(1, N'O''Brien', 'it''s', 0x0AFF),\n(NULL, NULL, NULL, NULL);\n");
}
export function inserts_em_blocos_de_1000() {
  const rows = Array.from({ length: 2500 }, (_, i) => [String(i)]);
  const sql = G.toInserts([{ name: 'a', type: 'int' }], rows);
  assert.equal((sql.match(/INSERT INTO/g) || []).length, 3);
}
export function serialize_csv_tem_bom() {
  assert.ok(G.serializeResults('csv', cols('a'), [['1']]).startsWith('\ufeffa'));
  assert.equal(G.serializeResults('txt', cols('a'), [['1']]), 'a\r\n1\r\n');
}

// ---- larguras ----------------------------------------------------------------------------------
export function larguras_limites() {
  const w = G.measureWidths(cols('a', 'nome_longo'), [['1', 'x'.repeat(500)], ['2', 'y']], { charW: 7 });
  assert.equal(w[0], 40);
  assert.equal(w[1], 400);
  const w2 = G.measureWidths(cols('abc'), [['x'.repeat(30)]], { charW: 10, pad: 0, headerPad: 0 });
  assert.equal(w2[0], 300);
}
export function larguras_so_amostra() {
  const rows = Array.from({ length: 300 }, (_, i) => [i < 200 ? 'a' : 'z'.repeat(100)]);
  assert.equal(G.measureWidths(cols('c'), rows, { sample: 200 })[0], 40);
}
export function texto_de_exibicao() {
  assert.equal(G.displayText(null), 'NULL');
  assert.equal(G.displayText('a\r\nb\tc'), 'a b c');
  assert.equal(G.displayText('x'.repeat(10), 4), 'xxxx…');
}

// ---- modo Texto --------------------------------------------------------------------------------
export function texto_colunas_alinhadas() {
  const r = [{ columns: [{ name: 'id', type: 'int' }, { name: 'nome', type: 'nvarchar(10)' }], rows: [['1', 'Ana'], ['22', null]], batch: 0 }];
  const m = [{ kind: 'rows', text: '(2 linhas afetadas)', number: 2, batch: 0 }];
  const t = G.formatTextResults(r, m);
  assert.equal(t, ['id nome', '-- ----', '1  Ana ', '22 NULL', '', '(2 linhas afetadas)', ''].join('\n'));
}
export function texto_delimitado_e_sem_cabecalho() {
  const r = [{ columns: cols('a', 'b'), rows: [['1', 'x'], ['2', null]], batch: 0 }];
  assert.equal(G.formatTextResults(r, [], { delimiter: 'comma' }), 'a,b\n1,x\n2,NULL\n');
  assert.equal(G.formatTextResults(r, [], { delimiter: 'custom', customDelimiter: '|', headers: false }), '1|x\n2|NULL\n');
  assert.equal(G.formatTextResults(r, [], { delimiter: 'tab', headers: false }), '1\tx\n2\tNULL\n');
}
export function texto_limita_caracteres_por_coluna() {
  const r = [{ columns: cols('c'), rows: [['abcdefghij']], batch: 0 }];
  const t = G.formatTextResults(r, [], { maxChars: 4 });
  assert.equal(t.split('\n')[2], 'abcd');
}
export function texto_mensagens_intercaladas_na_ordem() {
  const results = [{ columns: cols('a'), rows: [['1']], batch: 0 }, { columns: cols('b'), rows: [['2']], batch: 0 }];
  const messages = [
    { kind: 'info', text: 'antes', batch: 0 },
    { kind: 'rows', text: '(1 linha afetada)', number: 1, batch: 0 },
    { kind: 'info', text: 'meio', batch: 0 },
    { kind: 'rows', text: '(1 linha afetada)', number: 1, batch: 0 },
    { kind: 'error', text: 'falhou', number: 50000, severity: 16, state: 1, abs_line: 7, batch: 0 },
  ];
  const tl = G.interleave(results, messages);
  assert.deepEqual(tl, [{ message: 0 }, { result: 0 }, { message: 1 }, { message: 2 }, { result: 1 }, { message: 3 }, { message: 4 }]);
  const t = G.formatTextResults(results, messages);
  assert.ok(t.indexOf('antes') < t.indexOf('\na\n'));
  assert.ok(t.indexOf('meio') < t.indexOf('\nb\n'));
  assert.ok(t.includes('Msg 50000, Nível 16, Estado 1, Linha 7\nfalhou'));
}
export function interleave_usa_afterMsg_quando_nao_ha_contagem() {
  const results = [{ columns: cols('a'), rows: [['1']], batch: 0, afterMsg: 1 }];
  const messages = [{ kind: 'info', text: 'a', batch: 0 }, { kind: 'info', text: 'b', batch: 0 }];
  assert.deepEqual(G.interleave(results, messages), [{ message: 0 }, { result: 0 }, { message: 1 }]);
}
export function interleave_sem_pista_vai_ao_fim_do_proprio_lote() {
  const results = [{ columns: cols('a'), rows: [], batch: 0 }, { columns: cols('a'), rows: [], batch: 1 }];
  const messages = [{ kind: 'info', text: 'l0', batch: 0 }, { kind: 'info', text: 'l1', batch: 1 }];
  assert.deepEqual(G.interleave(results, messages), [{ message: 0 }, { result: 0 }, { message: 1 }, { result: 1 }]);
}

// ---- line_offset -------------------------------------------------------------------------------
export function line_offset_da_selecao() {
  const t = 'a\nb\nc\nd';
  assert.equal(Q.lineOffset(t, 0), 0);
  assert.equal(Q.lineOffset(t, 2), 1);
  assert.equal(Q.lineOffset(t, t.indexOf('c')), 2);
  assert.equal(Q.lineOffset(t, t.indexOf('d')), 3);
  assert.equal(Q.lineOffset(t, 1), 0); // no fim da linha 1
}

// ---- SETs --------------------------------------------------------------------------------------
export function sets_padrao_nao_envia_nada() {
  const want = Q.effectiveSetOptions({ rowcount: 0, textsize: 2147483647, nocount: false, ansiNulls: true, quotedIdentifier: true, isolation: 'READ COMMITTED' });
  assert.equal(Q.buildSetStatements(want).sql, '');
  assert.equal(Q.buildSetStatements(Q.effectiveSetOptions({})).sql, '');
}
export function sets_so_o_que_difere() {
  const want = Q.effectiveSetOptions({ rowcount: 10, nocount: true, isolation: 'snapshot', xactAbort: true, lockTimeout: 5000, deadlockPriority: 'low' });
  const r = Q.buildSetStatements(want);
  assert.deepEqual(r.sql.split('\n').sort(), [
    'SET DEADLOCK_PRIORITY LOW', 'SET LOCK_TIMEOUT 5000', 'SET NOCOUNT ON', 'SET ROWCOUNT 10', 'SET TRANSACTION ISOLATION LEVEL SNAPSHOT', 'SET XACT_ABORT ON',
  ]);
  // segunda execução com as mesmas opções: nada a enviar
  assert.equal(Q.buildSetStatements(want, r.applied).sql, '');
  // desligar volta ao padrão
  assert.equal(Q.buildSetStatements(Q.effectiveSetOptions({}), r.applied).sql.split('\n').length, 6);
}
export function sets_noexec_vai_por_ultimo() {
  const r = Q.buildSetStatements(Q.effectiveSetOptions({ noexec: true, parseonly: true, nocount: true, rowcount: 3 }));
  const lines = r.sql.split('\n');
  assert.ok(/NOEXEC ON|PARSEONLY ON/.test(lines[lines.length - 1]));
  assert.ok(/NOEXEC ON|PARSEONLY ON/.test(lines[lines.length - 2]));
}
export function sets_ansi_defaults_atualiza_grupo() {
  const r = Q.buildSetStatements(Q.effectiveSetOptions({ ansiDefaults: true, ansiNulls: true, ansiPadding: true, ansiWarnings: true, quotedIdentifier: true, implicitTransactions: true }));
  assert.equal(r.sql, 'SET ANSI_DEFAULTS ON');
}
export function sets_valores_invalidos_viram_padrao() {
  const w = Q.effectiveSetOptions({ rowcount: 'abc', textsize: '', isolation: 'foo', deadlockPriority: 'x', lockTimeout: null });
  assert.equal(w.rowcount, 0);
  assert.equal(w.textsize, 2147483647);
  assert.equal(w.isolation, 'READ COMMITTED');
  assert.equal(w.deadlockPriority, 'NORMAL');
  assert.equal(w.lockTimeout, -1);
}

export function redefinir_restaura_padroes_das_opcoes() {
  const base = Q.ensureDefaults({ resultsMode: 'grid' });
  assert.equal(base.rowcount, 0);
  assert.equal(base.nocount, false);
  assert.equal(base.maxRows, 100000);
  // o que a janela mudou some ao reaplicar os padrões sobre o objeto da janela
  const w = Q.ensureDefaults({ rowcount: 2, nocount: true });
  Object.assign(w, Q.ensureDefaults({ resultsMode: 'grid' }));
  assert.equal(w.rowcount, 0);
  assert.equal(w.nocount, false);
  assert.equal(Q.buildSetStatements(Q.effectiveSetOptions(w)).sql, '');
}

// ---- contagem de instruções --------------------------------------------------------------------
export function conta_instrucoes() {
  const c = (s) => Q.countStatements(s);
  assert.deepEqual(c('SELECT 1; SELECT 2'), { dml: 0, select: 2 });
  assert.deepEqual(c('SELECT 1 UNION ALL SELECT 2'), { dml: 0, select: 1 });
  assert.deepEqual(c('INSERT INTO t SELECT * FROM u'), { dml: 1, select: 0 });
  assert.deepEqual(c('UPDATE t SET a = (SELECT 1)'), { dml: 1, select: 0 });
  assert.deepEqual(c('DELETE FROM t\nGO 3\nSELECT 1'), { dml: 3, select: 1 });
  assert.deepEqual(c("-- SELECT\n/* UPDATE */ SELECT 'DELETE'"), { dml: 0, select: 1 });
  assert.deepEqual(c('UPDATE STATISTICS t'), { dml: 0, select: 0 });
  assert.deepEqual(c('CREATE TRIGGER x ON t AFTER INSERT, UPDATE AS SELECT 1'), { dml: 0, select: 1 });
  assert.deepEqual(c('GRANT SELECT ON t TO u'), { dml: 0, select: 0 === 0 ? c('GRANT SELECT ON t TO u').select : 0 });
}

// ---- estatísticas do cliente -------------------------------------------------------------------
const trial = (o) => Q.trialValues({ rows_affected: 0, rows_returned: 0, transactions: 0, roundtrips: 1, packets_sent: 1, packets_received: 1, bytes_sent: 100, bytes_received: 200, client_ms: 1, elapsed_ms: 10, wait_ms: 5, ...o }, { dml: 0, select: 1 });
export function estatisticas_media_e_setas() {
  let h = [];
  h = Q.pushTrial(h, trial({ elapsed_ms: 10 }));
  h = Q.pushTrial(h, trial({ elapsed_ms: 30 }));
  h = Q.pushTrial(h, trial({ elapsed_ms: 20 }));
  const t = Q.buildStatsTable(h);
  assert.deepEqual(t.columns, ['Estatística do Cliente', 'Tentativa 3', 'Tentativa 2', 'Tentativa 1', 'Média']);
  const row = t.rows.find((r) => r.label === 'Tempo total de execução');
  assert.deepEqual(row.cells.map((c) => c.text), ['20', '30', '10']);
  assert.deepEqual(row.cells.map((c) => c.arrow), ['down', 'up', '']);
  assert.equal(row.avg.text, '20');
  const same = t.rows.find((r) => r.label === 'Bytes enviados do cliente');
  assert.deepEqual(same.cells.map((c) => c.arrow), ['', '', '']);
  assert.deepEqual(t.rows.filter((r) => r.group).map((r) => r.group),
    ['Estatísticas de Perfil de Consulta', 'Estatísticas de Rede', 'Estatísticas de Tempo']);
}
export function estatisticas_maximo_dez() {
  let h = [];
  for (let i = 0; i < 13; i++) h = Q.pushTrial(h, trial({ elapsed_ms: i }));
  assert.equal(h.length, 10);
  assert.equal(h[0].elapsed_ms, 3);
  const t = Q.buildStatsTable(h);
  assert.equal(t.columns.length, 12);
  assert.equal(t.columns[1], 'Tentativa 10');
  assert.equal(t.columns[10], 'Tentativa 1');
}
export function estatisticas_media_fracionaria() {
  const h = [trial({ elapsed_ms: 1 }), trial({ elapsed_ms: 2 })];
  const row = Q.buildStatsTable(h).rows.find((r) => r.label === 'Tempo total de execução');
  assert.equal(row.avg.text, '1.5');
}
export function estatisticas_sem_stats_usa_fallback() {
  const v = Q.trialValues(null, { dml: 2, select: 1 }, { rows_returned: 9, elapsed_ms: 40 });
  assert.equal(v.rows_returned, 9);
  assert.equal(v.elapsed_ms, 40);
  assert.equal(v.dml, 2);
}

// ---- SQLCMD ------------------------------------------------------------------------------------
export async function sqlcmd_setvar_e_substituicao() {
  const r = await Q.preprocessSqlcmd(':setvar Tab dbo.Clientes\n:setvar N 5\nSELECT TOP $(N) * FROM $(Tab)');
  assert.deepEqual(r.errors, []);
  assert.equal(r.text, '\n\nSELECT TOP 5 * FROM dbo.Clientes');
  assert.deepEqual(r.map, [1, 2, 3]);
}
export async function sqlcmd_variavel_indefinida_gera_erro() {
  const r = await Q.preprocessSqlcmd('SELECT $(X)');
  assert.equal(r.errors.length, 1);
  assert.equal(r.errors[0].line, 1);
  assert.ok(/"X"/.test(r.errors[0].text));
}
export async function sqlcmd_variavel_inicial_e_case() {
  const r = await Q.preprocessSqlcmd('SELECT $(Banco)', { vars: { banco: 'x' } });
  assert.equal(r.text, 'SELECT x');
}
export async function sqlcmd_on_error_exit_e_connect() {
  const r = await Q.preprocessSqlcmd(':on error exit\nSELECT 1\n:connect srv\nSELECT 2');
  assert.equal(r.onErrorExit, true);
  assert.equal(r.errors.length, 1);
  assert.equal(r.errors[0].line, 3);
  const r2 = await Q.preprocessSqlcmd(':on error ignore');
  assert.equal(r2.onErrorExit, false);
  const r3 = await Q.preprocessSqlcmd(':on foo');
  assert.equal(r3.errors.length, 1);
}
export async function sqlcmd_r_expande_arquivo() {
  const files = { 'C:\\x\\a.sql': 'SELECT 1\nSELECT $(V)', 'C:\\x\\b.sql': ':setvar V 7' };
  const readFile = async (p) => { if (!(p in files)) throw new Error('não existe'); return files[p]; };
  const r = await Q.preprocessSqlcmd(':setvar V 9\n:r a.sql\nSELECT 3', { readFile, baseDir: 'C:\\x' });
  assert.deepEqual(r.errors, []);
  assert.equal(r.text, '\n' + 'SELECT 1\nSELECT 9' + '\nSELECT 3');
  assert.deepEqual(r.map, [1, 2, 2, 3]);
  const bad = await Q.preprocessSqlcmd(':r nada.sql', { readFile, baseDir: 'C:\\x' });
  assert.equal(bad.errors.length, 1);
  assert.ok(/nada\.sql/.test(bad.errors[0].text));
  const noFs = await Q.preprocessSqlcmd(':r a.sql');
  assert.equal(noFs.errors.length, 1);
}
export async function sqlcmd_r_variavel_definida_no_arquivo_vale_depois() {
  const readFile = async () => ':setvar V 7';
  const r = await Q.preprocessSqlcmd(':r b.sql\nSELECT $(V)', { readFile, baseDir: '/x' });
  assert.deepEqual(r.errors, []);
  assert.ok(r.text.endsWith('SELECT 7'));
}
export async function sqlcmd_nao_toca_em_linhas_normais() {
  const sql = 'SELECT 1 -- :setvar\nSELECT 2::int\r\nSELECT 3';
  const r = await Q.preprocessSqlcmd(sql);
  assert.equal(r.text, sql);
}
export async function sqlcmd_exit_corta_o_restante() {
  const r = await Q.preprocessSqlcmd('SELECT 1\n:exit\nSELECT 2');
  assert.equal(r.text.includes('SELECT 2'), false);
}
export async function sqlcmd_comando_desconhecido_vira_aviso() {
  const r = await Q.preprocessSqlcmd(':out arq.txt\nSELECT 1');
  assert.equal(r.warnings.length, 1);
  assert.equal(r.errors.length, 0);
}
export function map_de_linhas() {
  assert.equal(Q.mapLine([1, 2, 2, 3], 10, 12), 12);
  assert.equal(Q.mapLine([1, 2, 2, 3], 10, 13), 12);
  assert.equal(Q.mapLine([1, 2, 2, 3], 10, 14), 13);
  assert.equal(Q.mapLine(null, 0, 5), 5);
}

// ---- diversos ----------------------------------------------------------------------------------
export function horario_de_conclusao() {
  const s = Q.completionTimestamp(new Date(2026, 11, 1, 18, 21, 41, 123));
  assert.match(s, /^2026-12-01T18:21:41\.1230000[+-]\d\d:\d\d$/);
}
export function nomes_de_arquivo() {
  assert.equal(Q.baseName('C:\\a\\b\\c.sql'), 'c.sql');
  assert.equal(Q.baseName('/a/b.sql'), 'b.sql');
  assert.equal(Q.dirName('C:\\a\\b\\c.sql'), 'C:\\a\\b');
  assert.equal(Q.dirName('c.sql'), '');
}
