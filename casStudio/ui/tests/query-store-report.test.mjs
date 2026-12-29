// Relatórios do Repositório de Consultas: SQL, regressão, NULL e nós do Pesquisador (sem DOM).
import assert from 'node:assert/strict';
import * as QS from '../js/admin/query-store-pure.js';
import * as M from '../js/explorer-meta.js';

export function consultaDeMaiorConsumoEPonderada() {
  const sql = QS.topSql('duration', '24');
  assert.match(sql, /SUM\(rs\.avg_duration \* rs\.count_executions\) AS total_value/);
  assert.match(sql, /NULLIF\(SUM\(CASE WHEN 1 = 1 AND rs\.avg_duration IS NOT NULL THEN rs\.count_executions END\), 0\)/);
  assert.match(sql, /DATEADD\(hour, -24, SYSDATETIMEOFFSET\(\)\)/);
  assert.match(sql, /ORDER BY a\.total_value DESC$/);
  assert.match(QS.topSql('executions', '1'), /SUM\(rs\.count_executions\) AS total_value/);
  assert.throws(() => QS.topSql('x', '24'), /inválida/);
  assert.throws(() => QS.topSql('rows', '24; DROP'), /inválido/);
}
export function consultaDeRegressaoComparaPeriodos() {
  const sql = QS.regressedSql('duration', '24');
  assert.match(sql, /DATEADD\(hour, -48,/);
  assert.match(sql, /WHERE a\.recent_value > a\.previous_value/);
  assert.match(sql, /ORDER BY \(a\.recent_value - a\.previous_value\) \* a\.recent_executions DESC$/);
  assert.match(QS.regressedSql('executions', '1'), /ORDER BY a\.recent_value - a\.previous_value DESC$/);
}
export function calculoDeRegressaoENuloVazio() {
  assert.equal(QS.regressionPercent(100, 250), 150);
  assert.equal(QS.regressionPercent(null, 5), null);
  assert.equal(QS.regressionPercent(0, 5), null);
  assert.equal(QS.formatNumber(null, 1000), '');
  assert.equal(QS.formatNumber(0), '0');
  assert.equal(QS.formatNumber(1500, 1000), '1,5');
}
export function ultimaExecucaoNaHoraLocal() {
  const d = new Date(Date.UTC(2026, 11, 29, 6, 30, 14)), p = (n) => String(n).padStart(2, '0');
  const esperado = `${p(d.getDate())}/${p(d.getMonth() + 1)}/${d.getFullYear()} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
  assert.equal(QS.localTime('2026-12-29 06:30:14.7580000 +00:00'), esperado);
  assert.equal(QS.localTime('2026-12-29 03:30:14.7580000 -03:00'), esperado);
  assert.equal(QS.localTime(null), '');
}
export function acoesDePlanoEFalha() {
  assert.equal(QS.forcePlanSql(3, '7'), 'EXEC sp_query_store_force_plan @query_id = 3, @plan_id = 7');
  assert.equal(QS.unforcePlanSql(3, 7), 'EXEC sp_query_store_unforce_plan @query_id = 3, @plan_id = 7');
  assert.equal(QS.removeQuerySql(3), 'EXEC sp_query_store_remove_query @query_id = 3');
  assert.throws(() => QS.removeQuerySql('3 OR 1'), /inválido/);
  assert.throws(() => QS.plansSql('x', 24), /inválido/);
  assert.equal(QS.forceFailure({ force_failure_count: 0 }), '');
  assert.match(QS.forceFailure({ force_failure_count: 2, last_force_failure_reason_desc: 'NO_PLAN' }), /2 vez.*NO_PLAN/);
}
export function noDoPesquisadorSoEmBancoDeUsuario() {
  assert.ok(M.databaseChildren('Vendas').some((n) => n.folder === 'query-store'));
  assert.ok(!M.databaseChildren('master').some((n) => n.folder === 'query-store'));
  assert.deepEqual(M.queryStoreChildren().map((n) => n.label), ['Maior consumo', 'Consultas em regressão']);
}
