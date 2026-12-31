// Testes das partes puras de admin/server*.js (sem DOM): node casStudio/ui/tests/run.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  csv, fmtLogDate, isoToMs, perSecond, pushRolling, chartScale, waitCategory, aggregateWaits, waitDeltas, sortRows,
  distinctValues, filterRows, headBlockers, parseLogText, filterLog, statEvents, requestChanges, attributeEvents,
  fnvHex, handleHash, textForHandle, pieSlices, arcPath, fmtNum, batchRate, cpuEstimate,
  parseConnList, addConn, removeConn, staleConns, availabilityGroupScript, haGroup, haRows, haSummary,
  logFiles, logFileLabel, fmtLogSize, agentLevel, logErrorText,
} from '../js/admin/server-pure.js';
import { configMap, diffConfig, buildConfigSql, splitGo, userOptionsSet, userOptionsValue, pendingRestart, permissionSql } from '../js/admin/server-config.js';
import { tableUsage, diskUsage, topQueries, norm, fmtKb, pagesToKb } from '../js/admin/server-report-defs.js';

const CFG = [
  { name: 'cost threshold for parallelism', value: '5', value_in_use: '5', minimum: '0', maximum: '32767', description: 'x', is_dynamic: '1', is_advanced: '1' },
  { name: 'fill factor (%)', value: '0', value_in_use: '0', minimum: '0', maximum: '100', description: 'y', is_dynamic: '0', is_advanced: '1' },
  { name: 'nested triggers', value: '1', value_in_use: '1', minimum: '0', maximum: '1', description: 'z', is_dynamic: '1', is_advanced: '0' },
  { name: 'user options', value: '0', value_in_use: '0', minimum: '0', maximum: '32767', description: 'w', is_dynamic: '1', is_advanced: '0' },
];

export function availabilityGroupScriptEscapaNomesEValidaOuvinte() {
  const replicas = ['nó 1', "nó'2", 'nó 3'].map((name, i) => ({ name, endpoint: `TCP://no${i + 1}:5022` }));
  const listener = { name: 'ag.exemplo', ip: '2001:db8::2', mask: '', port: 1500 };
  const sql = availabilityGroupScript('ag]1', replicas, listener);
  assert.match(sql, /^CREATE AVAILABILITY GROUP \[ag\]\]1\] WITH \(CLUSTER_TYPE = EXTERNAL\)/);
  assert.match(sql, /N'nó''2' WITH \(ENDPOINT_URL = N'TCP:\/\/no2:5022'/);
  assert.ok(sql.endsWith("LISTENER N'ag.exemplo' (WITH IP ((N'2001:db8::2')), PORT = 1500);"));
  assert.doesNotMatch(availabilityGroupScript('ag', replicas), /LISTENER|SECONDARY_ROLE/);
  assert.match(availabilityGroupScript('ag', replicas.map((r) => ({ ...r, read: 'READ_ONLY' }))), /FAILOVER_MODE = AUTOMATIC, SECONDARY_ROLE \(ALLOW_CONNECTIONS = READ_ONLY\)\),/);
  assert.throws(() => availabilityGroupScript('ag', [replicas[0], replicas[1], replicas[0]]), /nomes válidos e distintos/);
  assert.throws(() => availabilityGroupScript('ag', replicas, { ...listener, port: 0 }), /porta de 1 a 65535/);
  assert.throws(() => availabilityGroupScript('ag', replicas, { ...listener, ip: '192.0.2.20' }), /IPv4 com máscara/);
  assert.throws(() => availabilityGroupScript('ag', replicas, { ...listener, ip: '192.0.2.20', mask: '255.0.255.0' }), /IPv4 com máscara/);
  assert.match(availabilityGroupScript('ag', replicas, { ...listener, ip: '192.0.2.20', mask: '255.255.255.0' }), /N'192.0.2.20', N'255.255.255.0'/);
}

export function configDiffSoDoQueMudou() {
  const cfg = configMap(CFG);
  const edited = new Map([['cost threshold for parallelism', 7], ['fill factor (%)', 0], ['nested triggers', 1]]);
  const ch = diffConfig(cfg, edited);
  assert.deepEqual(ch.map((c) => [c.name, c.from, c.to]), [['cost threshold for parallelism', 5, 7]]);
  assert.equal(diffConfig(cfg, new Map([['nested triggers', 1]])).length, 0);
}

export function configValidaFaixaEInteiro() {
  const cfg = configMap(CFG);
  assert.throws(() => diffConfig(cfg, new Map([['fill factor (%)', 101]])), /entre 0 e 100/);
  assert.throws(() => diffConfig(cfg, new Map([['fill factor (%)', 1.5]])), /inteiro/);
  assert.throws(() => diffConfig(cfg, new Map([['fill factor (%)', NaN]])), /inteiro/);
}

export function sqlLigaShowAdvancedQuandoPrecisoEDevolve() {
  const cfg = configMap(CFG);
  const adv = diffConfig(cfg, new Map([['cost threshold for parallelism', 7]]));
  const sql = buildConfigSql(adv, 0);
  assert.match(sql, /^EXEC sp_configure N'show advanced options', 1;\nRECONFIGURE WITH OVERRIDE;\nGO\nEXEC sp_configure N'cost threshold for parallelism', 7;\nRECONFIGURE WITH OVERRIDE;\nGO\nEXEC sp_configure N'show advanced options', 0;\nRECONFIGURE WITH OVERRIDE;$/);
  assert.equal(splitGo(sql).length, 3);
  // já visível: não mexe em show advanced options
  assert.doesNotMatch(buildConfigSql(adv, 1), /show advanced/);
  // não avançada: nunca liga
  const basic = diffConfig(cfg, new Map([['nested triggers', 0]]));
  assert.equal(buildConfigSql(basic, 0), "EXEC sp_configure N'nested triggers', 0;\nRECONFIGURE WITH OVERRIDE;");
  assert.equal(buildConfigSql([], 0), '');
}

export function sqlCitaNomeComAspas() {
  const sql = buildConfigSql([{ name: "a'b", to: 1, advanced: false }], 1);
  assert.match(sql, /N'a''b'/);
}

export function opcoesDeConexaoSaoBits() {
  assert.equal(userOptionsValue(new Set(['ANSI_WARNINGS', 'NOCOUNT'])), 8 + 512);
  assert.deepEqual([...userOptionsSet(8 + 512)].sort(), ['ANSI_WARNINGS', 'NOCOUNT']);
  assert.equal(userOptionsSet(0).size, 0);
}

export function reinicializacaoPendente() {
  const after = configMap([{ ...CFG[1], value: '80', value_in_use: '0' }, CFG[0]]);
  assert.deepEqual(pendingRestart(after, ['fill factor (%)', 'cost threshold for parallelism']), ['fill factor (%)']);
}

export function deltaPorSegundoTrataContadorQueZerou() {
  assert.equal(perSecond(100, 160, 2000), 30);
  assert.equal(perSecond(100, 100, 1000), 0);
  assert.equal(perSecond(500, 40, 1000), 40); // zerou: recomeçou de 0
  assert.equal(perSecond(null, 10, 1000), 0);
  assert.equal(perSecond(10, 20, 0), 0);
}

export function lotesPorSegundoComFallback() {
  assert.deepEqual(batchRate({ counter: 10, stats: 5 }, { counter: 30, stats: 9 }, 2000), { value: 10, estimated: false });
  assert.deepEqual(batchRate({ counter: 0, stats: 5 }, { counter: 0, stats: 9 }, 2000), { value: 2, estimated: true });
  assert.deepEqual(batchRate(null, { counter: 0, stats: 1 }, 1000), { value: 0, estimated: true });
  assert.equal(cpuEstimate(6, 24), 25);
  assert.equal(cpuEstimate(100, 4), 100);
  assert.equal(cpuEstimate(2, 0), 100);
  assert.equal(cpuEstimate(null, 4), 0);
}

export function serieRolanteMantemNoMaximo() {
  const a = [];
  for (let i = 0; i < 70; i++) pushRolling(a, i, 60);
  assert.equal(a.length, 60);
  assert.equal(a[0], 10);
}

export function escalaDoGrafico() {
  assert.deepEqual(chartScale([0, 0]), { max: 1, ticks: [0, 0.5, 1] });
  assert.equal(chartScale([3.2]).max, 5);
  assert.equal(chartScale([7]).max, 10);
  assert.equal(chartScale([11]).max, 20);
  assert.equal(chartScale([140]).max, 200);
  assert.equal(chartScale([0.03], { minMax: 0.01 }).max, 0.05);
  assert.deepEqual(chartScale([42], { fixedMax: 100 }), { max: 100, ticks: [0, 50, 100] });
  assert.equal(chartScale([NaN, Infinity, 2]).max, 2);
}

export function esperasPorCategoria() {
  assert.equal(waitCategory('LCK_M_S'), 'Bloqueio');
  assert.equal(waitCategory('PAGEIOLATCH_SH'), 'E/S de Buffer');
  assert.equal(waitCategory('PAGELATCH_EX'), 'Trava de Buffer');
  assert.equal(waitCategory('LATCH_EX'), 'Trava');
  assert.equal(waitCategory('SOS_SCHEDULER_YIELD'), 'CPU');
  assert.equal(waitCategory('WRITELOG'), 'Log');
  assert.equal(waitCategory('ASYNC_NETWORK_IO'), 'E/S de Rede');
  assert.equal(waitCategory('XYZ'), 'Outros');
  assert.equal(waitCategory(null), 'Outros');
  const agg = aggregateWaits([
    { wait_type: 'LCK_M_S', waiting_tasks_count: '2', wait_time_ms: '100', signal_wait_time_ms: '1' },
    { wait_type: 'LCK_M_X', waiting_tasks_count: '1', wait_time_ms: '50', signal_wait_time_ms: '0' },
    { wait_type: 'WRITELOG', waiting_tasks_count: '0', wait_time_ms: '0', signal_wait_time_ms: '0' },
  ]);
  assert.deepEqual(agg.get('Bloqueio'), { ms: 150, count: 3, signal: 1 });
  assert.equal(agg.get('Log').ms, 0);
}

export function deltaDeEsperasOrdenaPeloMaior() {
  const a = aggregateWaits([{ wait_type: 'LCK_M_S', waiting_tasks_count: 1, wait_time_ms: 100 }, { wait_type: 'WRITELOG', waiting_tasks_count: 1, wait_time_ms: 10 }]);
  const b = aggregateWaits([{ wait_type: 'LCK_M_S', waiting_tasks_count: 2, wait_time_ms: 100 }, { wait_type: 'WRITELOG', waiting_tasks_count: 3, wait_time_ms: 410 }]);
  const d = waitDeltas(a, b, 2000);
  assert.equal(d[0].category, 'Log');
  assert.equal(d[0].msPerSec, 200);
  assert.equal(d[0].tasksPerSec, 1);
  assert.equal(d[1].msPerSec, 0);
  assert.equal(waitDeltas(null, b, 1000)[0].msPerSec, 0); // 1ª amostra sem referência
}

export function ordenacaoFiltroEValoresDistintos() {
  const rows = [{ a: '10', b: 'x' }, { a: '9', b: 'y' }, { a: null, b: 'x' }, { a: '100', b: '' }];
  assert.deepEqual(sortRows(rows, 'a').map((r) => r.a), [null, '9', '10', '100']);
  assert.deepEqual(sortRows(rows, 'a', 'desc').map((r) => r.a), ['100', '10', '9', null]);
  assert.deepEqual(sortRows(rows, 'b').map((r) => r.a), ['100', '10', null, '9']); // estável nos empates
  assert.deepEqual(distinctValues(rows, 'b'), ['', 'x', 'y']);
  assert.equal(filterRows(rows, { b: 'x' }).length, 2);
  assert.equal(filterRows(rows, { b: '' }).length, 4);
  assert.equal(filterRows(rows, { b: 'x', a: '10' }).length, 1);
  assert.equal(sortRows(rows, null).length, 4);
}

export function bloqueadorInicial() {
  const rows = [
    { session_id: 51, blocking_session_id: 0 }, { session_id: 52, blocking_session_id: 51 },
    { session_id: 53, blocking_session_id: 52 }, { session_id: 60, blocking_session_id: null },
  ];
  assert.deepEqual([...headBlockers(rows)], [51]);
}

export function datasDoLog() {
  assert.equal(fmtLogDate('2026-12-01 21:36:54.363'), '01/12/2026 21:36:54');
  assert.equal(fmtLogDate('2026-12-01T21:36:54.363Z'), '01/12/2026 21:36:54');
  assert.equal(fmtLogDate(null), '');
  assert.equal(fmtLogDate('ontem'), 'ontem');
  assert.equal(isoToMs('2026-12-01T21:36:16.026424300+00:00'), Date.UTC(2026, 11, 1, 21, 36, 16, 26));
  assert.ok(Number.isNaN(isoToMs('xx')));
  assert.ok(Number.isNaN(isoToMs(null)));
}

export function interpretaTextoDeLog() {
  const t = [
    '2026-12-01T21:36:05.659579Z  INFO cassql: Starting casSQL Server version="0.1.0"',
    '2026-12-01T21:36:05.704008Z  WARN cassql_net::server: casSQL TDS server bound',
    '2026-12-01 18:36:05.70 Server      Microsoft SQL Server 2022',
    '    continuação da linha',
    'texto solto',
  ].join('\n');
  const rows = parseLogText(t);
  assert.equal(rows.length, 4);
  assert.equal(rows[0].source, 'cassql');
  assert.match(rows[0].text, /^INFO Starting/);
  assert.match(rows[0].date, /^2026-12-01 \d{2}:36:05$/);
  assert.equal(rows[1].source, 'cassql_net::server');
  assert.equal(rows[2].source, 'Server');
  assert.match(rows[2].text, /2022\ncontinuação da linha$/);
  assert.equal(rows[3].text, 'texto solto');
}

export function filtraLog() {
  const rows = [
    { date: '2026-12-01 10:00:00', source: 'Server', text: 'iniciado' },
    { date: '2026-12-01 12:00:00', source: 'Logon', text: 'Login failed for user sa' },
    { date: '2026-12-02 09:00:00', source: 'Server', text: 'Erro de E/S' },
  ];
  assert.equal(filterLog(rows, { text: 'LOGIN' }).length, 1);
  assert.equal(filterLog(rows, { source: 'server' }).length, 2);
  assert.equal(filterLog(rows, { from: '2026-12-01 11:00:00' }).length, 2);
  assert.equal(filterLog(rows, { from: '2026-12-01 11:00:00', to: '2026-12-01 13:00:00' }).length, 1);
  assert.equal(filterLog(rows, {}).length, 3);
}

const stat = (hash, sample, n, total, rows, last) => ({ sql_hash: hash, sql_sample: sample, execution_count: String(n), total_elapsed_time: String(total), total_rows: String(rows), last_execution_time: last });

export function eventosDoProfilerAPartirDeDuasAmostras() {
  const t0 = [stat('0xa', 'SELECT 1', 2, 4000, 2, '2026-12-01T21:00:00.000000000+00:00')];
  const t1 = [
    stat('0xa', 'SELECT 1', 5, 10000, 5, '2026-12-01T21:00:05.000000000+00:00'),
    stat('0xb', 'EXEC p', 1, 8000, 10, '2026-12-01T21:00:04.000000000+00:00'),
    stat('0xc', 'sem mudança', 1, 1, 1, '2026-12-01T20:00:00.000000000+00:00'),
  ];
  const ev = statEvents([...t0, stat('0xc', 'sem mudança', 1, 1, 1, '2026-12-01T20:00:00.000000000+00:00')], t1);
  assert.equal(ev.length, 4); // 3 de 0xa + 1 de 0xb
  const a = ev.filter((e) => e.hash === '0xa');
  assert.equal(a.length, 3);
  assert.equal(a[0].durationMs, 2); // (10000-4000)/3 µs = 2000 µs = 2 ms
  assert.equal(a[0].rows, 1);
  assert.equal(a[0].name, 'sql_batch_completed');
  const b = ev.find((e) => e.hash === '0xb');
  assert.equal(b.durationMs, 8);
  assert.equal(b.rows, 10);
  assert.ok(ev[0].time <= ev[ev.length - 1].time);
  assert.equal(statEvents(t1, t1).length, 0);
  assert.equal(statEvents(null, [t0[0]]).length, 2); // 1ª amostra de lote novo conta desde 0
  assert.equal(statEvents(null, [stat('0xz', 'x', 500, 5, 0, '2026-12-01T21:00:00Z')]).length, 100); // teto por lote
}

export function mudancasDePedidos() {
  const p = [{ session_id: 1, request_id: 1 }, { session_id: 2, request_id: 7 }];
  const c = [{ session_id: 2, request_id: 7 }, { session_id: 3, request_id: 1 }];
  const d = requestChanges(p, c);
  assert.deepEqual(d.started.map((r) => r.session_id), [3]);
  assert.deepEqual(d.finished.map((r) => r.session_id), [1]);
  assert.equal(requestChanges(null, c).started.length, 2);
}

export function handleDoCasSqlLigaAoTextoDoLote() {
  // sql_handle real do casSQL: 0x02000000 + FNV-1a64(texto) em little-endian + request_id (8 bytes)
  const sql = "WAITFOR DELAY '00:00:08'; SELECT 1 AS tag_exp1";
  const hex = fnvHex(sql);
  const le = hex.match(/../g).reverse().join('');
  const handle = '0x02000000' + le + '0900000000000000';
  assert.equal(handleHash(handle), hex);
  assert.equal(handleHash('0x1234'), null);
  assert.equal(handleHash(null), null);
  assert.equal(textForHandle(handle, [{ sql_sample: 'outro' }, { sql_sample: sql }]), sql);
  assert.equal(textForHandle(handle, [{ sql_sample: 'outro' }]), null);
}

export function atribuiSessaoAoEventoPeloHandle() {
  const sql = 'SELECT 42';
  const le = fnvHex(sql).match(/../g).reverse().join('');
  const fin = [{ session_id: '57', request_id: '3', db: 'meubanco', sql_handle: '0x02000000' + le + '0300000000000000' }];
  const ev = attributeEvents([{ text: sql, session: null, db: null }, { text: 'outro', session: null, db: null }], fin);
  assert.equal(ev[0].session, 57);
  assert.equal(ev[0].db, 'meubanco');
  assert.equal(ev[1].session, null);
}

export function csvEscapaAspasVirgulasEQuebras() {
  assert.equal(csv(['a', { title: 'b' }], [['x,y', 'z"w'], [null, 'l1\nl2']]), 'a,b\r\n"x,y","z""w"\r\n,"l1\nl2"\r\n');
}

export function formatacaoDeNumeros() {
  assert.equal(fmtNum(1234.5, 1), '1.234,5');
  assert.equal(fmtNum(null), '');
  assert.equal(fmtNum('x'), '');
}

export function permissoesDeServidorGeramGrantDenyRevoke() {
  assert.equal(permissionSql('sa', 'ALTER TRACE', '', 'G'), 'GRANT ALTER TRACE TO [sa];');
  assert.equal(permissionSql('sa', 'ALTER TRACE', 'G', 'D'), 'DENY ALTER TRACE TO [sa];');
  assert.equal(permissionSql('sa', 'ALTER TRACE', 'D', ''), 'REVOKE ALTER TRACE FROM [sa];');
  assert.equal(permissionSql('sa', 'ALTER TRACE', 'D', 'G'), 'REVOKE ALTER TRACE FROM [sa];\nGRANT ALTER TRACE TO [sa];');
  assert.equal(permissionSql('sa', 'ALTER TRACE', '', 'W'), 'GRANT ALTER TRACE TO [sa] WITH GRANT OPTION;');
  assert.equal(permissionSql('sa', 'X', 'G', 'G'), '');
  assert.equal(permissionSql('a]b', 'X', '', 'D'), 'DENY X TO [a]]b];');
}

export function usoDeDiscoPorTabela() {
  // linhas de sys.dm_db_partition_stats: heap (index_id 0) + índice não clusterizado (2)
  const t = tableUsage([
    { sch: 'dbo', tbl: 'Pedido', index_id: '1', row_count: '4', reserved_page_count: '3', used_page_count: '2', in_row_data_page_count: '1', lob_used_page_count: '0', row_overflow_used_page_count: '0' },
    { sch: 'dbo', tbl: 'Pedido', index_id: '2', row_count: '4', reserved_page_count: '2', used_page_count: '1', in_row_data_page_count: '1', lob_used_page_count: '0', row_overflow_used_page_count: '0' },
    { sch: 'dbo', tbl: 'Cliente', index_id: '0', row_count: '3', reserved_page_count: '1', used_page_count: '1', in_row_data_page_count: '1', lob_used_page_count: '0', row_overflow_used_page_count: '0' },
  ]);
  assert.equal(t[0].name, 'dbo.Pedido'); // maior reservado primeiro
  assert.equal(t[0].rows, 4); // índice não clusterizado não soma linhas
  assert.equal(t[0].reservedKb, 40);
  assert.equal(t[0].dataKb, 8);
  assert.equal(t[0].indexKb, 16); // usado (3 págs) − dados (1 pág)
  assert.equal(t[0].unusedKb, 16); // reservado (5) − usado (3)
  assert.equal(t[1].name, 'dbo.Cliente');
}

export function usoDeDiscoDoBanco() {
  const files = [{ type_desc: 'ROWS', size: '1024' }, { type_desc: 'LOG', size: '256' }];
  const tables = [{ reservedKb: 16, dataKb: 10, indexKb: 4, unusedKb: 2 }];
  const d = diskUsage(files, tables, { 'Log Size (MB)': '2', 'Log Space Used (%)': '50' });
  assert.equal(d.dataSize, 8192);
  assert.equal(d.logSize, 2048);
  assert.equal(d.free, 8192 - 16);
  assert.deepEqual(d.logPie.map((x) => x.value), [1024, 1024]);
  assert.equal(diskUsage(files, tables, null).logPie.length, 0); // sem DBCC SQLPERF: sem pizza de log
  assert.equal(pagesToKb(3), 24);
}

export function consultasPrincipaisOrdenadas() {
  const rows = [
    { sql_sample: 'A', execution_count: '1', avg_elapsed_time: '1000', total_elapsed_time: '1000', max_elapsed_time: '1000', total_rows: '1' },
    { sql_sample: 'B\n  x', execution_count: '10', avg_elapsed_time: '500', total_elapsed_time: '5000', max_elapsed_time: '900', total_rows: '2' },
  ];
  assert.deepEqual(topQueries(rows, 'avg').map((r) => r.sample), ['A', 'B x']);
  assert.deepEqual(topQueries(rows, 'total').map((r) => r.sample), ['B x', 'A']);
  assert.equal(topQueries(rows, 'total', 1).length, 1);
  assert.equal(topQueries(rows, 'avg')[0].avgMs, 1); // µs → ms
}

export function nomesDeRelatorioIgnoramAcentosECaixa() {
  assert.equal(norm('Uso do Disco por Partição'), 'uso do disco por particao');
  assert.equal(norm('  Estatísticas — Lote  '), 'estatisticas lote');
  assert.equal(fmtKb(512), '512 KB');
  assert.equal(fmtKb(2048), '2 MB');
}

export function listaDeConexoesOrfas() {
  assert.deepEqual(parseConnList(null), []);
  assert.deepEqual(parseConnList('lixo{'), []);
  assert.deepEqual(parseConnList('{"a":1}'), []);
  assert.deepEqual(parseConnList('[{"conn":3,"token":"t"},{"conn":"x","token":"t"},null,{"conn":4}]'), [{ conn: 3, token: 't' }]);
  let l = addConn([], 5, 'a');
  l = addConn(l, 5, 'a'); // sem duplicar
  l = addConn(l, 6, 'a');
  assert.deepEqual(l.map((x) => x.conn), [5, 6]);
  assert.deepEqual(removeConn(l, 5, 'a').map((x) => x.conn), [6]);
  assert.equal(removeConn(l, 5, 'b').length, 2); // outro token não remove
  // só desconecta as do token atual; as de outro backend (ids recomeçam em 1) são apenas descartadas
  assert.deepEqual(staleConns([{ conn: 2, token: 'a' }, { conn: 1, token: 'velho' }], 'a'), { reap: [2], drop: 1 });
  assert.deepEqual(staleConns([], 'a'), { reap: [], drop: 0 });
}

export function pizza() {
  const s = pieSlices([1, 1, 2]);
  assert.equal(s.length, 3);
  assert.ok(Math.abs(s[2].end - Math.PI * 2) < 1e-9);
  assert.equal(s[2].frac, 0.5);
  assert.deepEqual(pieSlices([0, 0]).map((x) => x.frac), [0, 0]);
  assert.match(arcPath(50, 50, 40, 0, Math.PI / 2), /^M50 50 L50\.00 10\.00 A40 40 0 0 1 90\.00 50\.00 Z$/);
  assert.match(arcPath(50, 50, 40, 0, Math.PI * 1.5), / 0 1 1 /); // arco grande
  assert.match(arcPath(50, 50, 40, 0, Math.PI * 2), /^M50 10 A40 40 0 1 1/); // círculo completo
}

export function arquivosDeLogOrdenados() {
  const row = (n) => ({ 'Archive #': String(n), Date: '12/29/2026  04:17', 'Log File Size (Byte)': '2048' });
  const files = logFiles([row(2), row(10), row(0)]);
  assert.deepEqual(files.map((f) => f.archive), [0, 2, 10]);
  assert.equal(logFileLabel(files[0]), 'Atual - 29/12/2026 04:17 (2,0 KB)');
  assert.equal(logFileLabel({ archive: 0 }), 'Atual');
}

export function tamanhoDoLog() {
  assert.equal(fmtLogSize(0), '0 B');
  assert.equal(fmtLogSize(1023), '1023 B');
  assert.equal(fmtLogSize(1536), '1,5 KB');
  assert.equal(fmtLogSize(3 * 1024 * 1024), '3,0 MB');
  assert.equal(fmtLogSize(undefined), '');
}

export function origemDoAgent() {
  assert.deepEqual(['1', 2, '3', '9', null].map(agentLevel), ['Erro', 'Aviso', 'Informação', '9', '']);
}

export function mensagemDePermissaoDoLog() {
  assert.equal(logErrorText({ number: 229 }), 'Sem permissão no log de erros do SQL Server.');
  assert.equal(logErrorText({ response: { messages: [{ kind: 'error', number: 27219 }] } }, 2), 'Sem permissão no log de erros do SQL Server Agent.');
  assert.equal(logErrorText(new Error('conexão perdida')), 'conexão perdida');
}

export function painelDoClusterListaOsLimitesDaVersao() {
  const source = readFileSync(new URL('../js/admin/ha.js', import.meta.url), 'utf8');
  const limits = source.slice(source.indexOf('const LIMITS'), source.indexOf('const SETUP'));
  for (const limit of ['experimental', 'cassql_enable_raft_v4', 'SELECT INTO', '32 MiB', '64 KiB', 'ALTER AVAILABILITY GROUP']) assert.ok(limits.includes(limit), limit);
  for (const old of ['1 GiB', 'Uma instrução por lote', 'só o banco master', '0.2.7', '1222']) assert.ok(!limits.includes(old), old);
}

export function painelDoClusterSoOfereceOQueONoPodeFazer() {
  const replicas = (leader, local = 1) => [1, 2, 3].map((id) => ({ raft_node_id: id, is_local: id === local ? 1 : 0, raft_is_voter: 1,
    endpoint_url: `TCP://10.0.0.${id}:7000`, role_desc: !leader ? 'RESOLVING' : id === leader ? 'PRIMARY' : 'SECONDARY' }));
  const members = (...joined) => [1, 2, 3].map((id) => ({ ag_name: 'ag', replica_server_name: `no${id}`, raft_node_id: String(id),
    join_state: joined.includes(id) ? '1' : '0', dns_name: 'vendas', port: 1500 }));
  const can = (rows, group) => { const g = haGroup(rows, group); return ['create', 'join', 'failover', 'drop'].filter((name) => g[name]).join(); };
  assert.equal(can(replicas(1), []), 'create');
  assert.equal(can(replicas(2), []), '');
  assert.equal(can(replicas(1).slice(0, 2), []), '');
  assert.equal(can(replicas(1), null), '');
  assert.equal(can(replicas(1), members(1)), 'drop');
  assert.equal(can(replicas(1, 2), members(1)), 'join');
  assert.equal(can(replicas(1, 2), members(1, 2)), 'failover');
  assert.equal(can(replicas(3, 3), members(1)), 'join,drop'); // eleita sozinha antes de aderir
  assert.equal(can(replicas(0), members(1, 2, 3)), '');
  assert.equal(haGroup(replicas(1), members(1, 2)).text, 'Grupo: ag · ouvinte vendas:1500 · sem adesão: no3');
}

export function painelDoClusterAcompanhaTrocaDeLider() {
  const replica = (id, role, link, lag = null, sync = null) => ({ raft_node_id: id, replica_server_name: `no${id}`,
    role_desc: role, connected_state_desc: link, is_local: id === 1 ? 1 : 0, raft_entries_behind: lag, synchronization_state_desc: sync });
  const before = haRows([replica(1, 'PRIMARY', 'CONNECTED', '0', 'SYNCHRONIZED'), replica(2, 'SECONDARY', 'CONNECTED', '7'),
    replica(3, 'SECONDARY', 'DISCONNECTED', null, 'NOT SYNCHRONIZING')]);
  assert.deepEqual(before.map((r) => r.behind), ['0', '7', 'Desconhecido (nó desconectado)']);
  assert.equal(before[0].sync, 'Sincronizada');
  const first = haSummary(before, 4, null);
  assert.equal(first.text, 'Líder: no1 · mandato 4 · 3 nó(s), 1 desconectado(s)');
  assert.equal(first.change, null);
  const after = haRows([replica(1, 'SECONDARY', null), replica(2, 'PRIMARY', 'CONNECTED')]);
  assert.equal(after[0].link, 'Desconhecido');
  assert.equal(after[1].behind, 'Desconhecido');
  assert.equal(haSummary(after, 5, first.leader).change, 'Troca de líder: no1 para no2');
  assert.match(haSummary(haRows([replica(1, 'RESOLVING', null)]), 5, 'no2').text, /^Sem líder confirmado/);
}
