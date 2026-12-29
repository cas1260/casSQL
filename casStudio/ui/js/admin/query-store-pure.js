// Repositório de Consultas (Query Store): lógica pura, sem DOM. Dono: agente ADMIN-DB.
import { qn } from '../sql.js';

export const TITLE = 'Repositório de Consultas';
export const supportsQueryStore = (db) => !['master', 'tempdb'].includes(String(db).toLowerCase());

export const OPTIONS_SQL = `SELECT desired_state_desc, actual_state_desc, readonly_reason, current_storage_size_mb, flush_interval_seconds, interval_length_minutes,
  max_storage_size_mb, stale_query_threshold_days, max_plans_per_query, query_capture_mode_desc, size_based_cleanup_mode_desc
FROM sys.database_query_store_options`;

export const CAPTURE_MODES = [['ALL', 'Todas'], ['AUTO', 'Automático'], ['NONE', 'Nenhuma'], ['CUSTOM', 'Personalizado']];
export const CLEANUP_MODES = [['AUTO', 'Automático'], ['OFF', 'Desligado']];
export const MODE_NAME = { OFF: 'Desligado', READ_WRITE: 'Leitura e gravação', READ_ONLY: 'Somente leitura', ERROR: 'Erro' };
const READONLY_REASON = { 1: 'o banco de dados está somente leitura', 2: 'o banco de dados está em modo de usuário único', 4: 'o banco de dados está em modo de emergência', 8: 'réplica secundária',
  65536: 'o limite de tamanho foi atingido', 131072: 'o limite de instruções diferentes foi atingido', 262144: 'o limite de memória foi atingido', 524288: 'o limite de disco foi atingido' };

/** [chave do estado, coluna, rótulo, mínimo] */
export const NUMBERS = [
  ['flush', 'flush_interval_seconds', 'Intervalo de liberação de dados (segundos)', 1],
  ['interval', 'interval_length_minutes', 'Intervalo de coleta de estatísticas (minutos)', 1],
  ['maxStorage', 'max_storage_size_mb', 'Tamanho máximo (MB)', 1],
  ['stale', 'stale_query_threshold_days', 'Limite de consultas obsoletas (dias)', 0],
  ['maxPlans', 'max_plans_per_query', 'Máximo de planos por consulta', 0],
];

const text = (v) => (v == null ? '' : String(v));

export function stateFromOptions(r = {}) {
  const st = { mode: text(r.desired_state_desc) || 'OFF', capture: text(r.query_capture_mode_desc), cleanup: text(r.size_based_cleanup_mode_desc) };
  for (const [k, col] of NUMBERS) st[k] = text(r[col]);
  return st;
}

function integer(value, label, min) {
  const s = String(value).trim();
  const n = Number(s);
  if (!/^\d+$/.test(s) || n < min || n > 2147483647) throw new Error(`${label}: informe um número inteiro de ${min} a 2147483647.`);
  return n;
}

function choice(value, list, label) {
  if (!list.some(([v]) => v === value)) throw new Error(`${label}: opção inválida.`);
  return value;
}

/** ALTER DATABASE só com o que mudou; [] quando nada mudou. */
export function alterStatements(db, before, after) {
  const head = `ALTER DATABASE ${qn(db)} SET QUERY_STORE`;
  if (after.mode === 'OFF') return before.mode === 'OFF' ? [] : [`${head} = OFF`];
  const changed = (k) => String(after[k]).trim() !== String(before[k]).trim();
  const num = (k) => { const [, , label, min] = NUMBERS.find((n) => n[0] === k); return integer(after[k], label, min); };
  const parts = [];
  if (changed('mode')) {
    if (after.mode !== 'READ_WRITE') throw new Error('Modo de operação: opção inválida.');
    parts.push('OPERATION_MODE = READ_WRITE');
  }
  if (changed('stale')) parts.push(`CLEANUP_POLICY = (STALE_QUERY_THRESHOLD_DAYS = ${num('stale')})`);
  if (changed('flush')) parts.push(`DATA_FLUSH_INTERVAL_SECONDS = ${num('flush')}`);
  if (changed('interval')) parts.push(`INTERVAL_LENGTH_MINUTES = ${num('interval')}`);
  if (changed('maxStorage')) parts.push(`MAX_STORAGE_SIZE_MB = ${num('maxStorage')}`);
  if (changed('capture')) parts.push(`QUERY_CAPTURE_MODE = ${choice(after.capture, CAPTURE_MODES, 'Modo de captura')}`);
  if (changed('cleanup')) parts.push(`SIZE_BASED_CLEANUP_MODE = ${choice(after.cleanup, CLEANUP_MODES, 'Limpeza por tamanho')}`);
  if (changed('maxPlans')) parts.push(`MAX_PLANS_PER_QUERY = ${num('maxPlans')}`);
  return parts.length ? [`${head} = ON (${parts.join(', ')})`] : [];
}

export const clearStatement = (db) => `ALTER DATABASE ${qn(db)} SET QUERY_STORE CLEAR`;

/** Mensagem clara para os erros esperados; os demais mantêm o texto do servidor. */
export function errorMessage(e) {
  const n = Number(e?.number);
  const msg = e?.message || String(e);
  if (n === 40510) return `O Repositório de Consultas não está disponível em um cluster Raft. ${msg}`;
  if ([229, 262, 297, 300, 916, 15247].includes(n)) return `Você não tem permissão para usar o Repositório de Consultas deste banco de dados. ${msg}`;
  if (n === 208 && /query_store/i.test(msg)) return `Este servidor não tem as exibições do Repositório de Consultas; atualize o casSQL. ${msg}`;
  return msg;
}
export const reasonText = (v) => (Number(v) ? `${READONLY_REASON[Number(v)] || 'motivo não identificado'} (${v})` : '');

// ---- Relatórios -------------------------------------------------------------------------------
export const REPORTS = { top: 'Maior consumo', regressed: 'Consultas em regressão' };
/** Só o que o casSQL mede: CPU e leituras vêm NULL. Tempo em microssegundos no servidor; `scale` converte para milissegundos. */
export const METRICS = [['duration', 'Duração (ms)', 'avg_duration', 1000],
  ['rows', 'Linhas', 'avg_rowcount', 1], ['executions', 'Execuções', null, 1]];
export const PERIODS = [['1', 'Última hora'], ['24', 'Últimas 24 horas'], ['168', 'Últimos 7 dias'], ['720', 'Últimos 30 dias']];
export const metricOf = (key) => {
  const m = METRICS.find((x) => x[0] === key);
  if (!m) throw new Error('Métrica: opção inválida.');
  return m;
};

const id = (v, label) => {
  const s = String(v).trim();
  if (!/^[1-9]\d{0,17}$/.test(s)) throw new Error(`${label}: identificador inválido.`);
  return s;
};
const ago = (hours) => `DATEADD(hour, -${hours}, SYSDATETIMEOFFSET())`;
const hoursOf = (v) => Number(id(v, 'Período'));
/** média ponderada por execuções; intervalos sem a medida não entram no divisor. */
const weighted = (col, when = '1 = 1') => `SUM(CASE WHEN ${when} THEN rs.${col} * rs.count_executions END) / NULLIF(SUM(CASE WHEN ${when} AND rs.${col} IS NOT NULL THEN rs.count_executions END), 0)`;
const STATS = `FROM sys.query_store_runtime_stats AS rs
    JOIN sys.query_store_runtime_stats_interval AS i ON i.runtime_stats_interval_id = rs.runtime_stats_interval_id
    JOIN sys.query_store_plan AS p ON p.plan_id = rs.plan_id`;
const TEXT_JOIN = `JOIN sys.query_store_query AS q ON q.query_id = a.query_id
JOIN sys.query_store_query_text AS t ON t.query_text_id = q.query_text_id`;

export function topSql(metric, hours) {
  const [, , col] = metricOf(metric);
  const total = col ? `SUM(rs.${col} * rs.count_executions)` : 'SUM(rs.count_executions)';
  const avg = col ? weighted(col) : 'NULL';
  return `SELECT TOP (25) a.query_id, t.query_sql_text, q.last_execution_time, a.executions, a.avg_value, a.total_value
FROM (SELECT p.query_id, SUM(rs.count_executions) AS executions, ${avg} AS avg_value, ${total} AS total_value
    ${STATS}
    WHERE i.start_time >= ${ago(hoursOf(hours))}
    GROUP BY p.query_id) AS a
${TEXT_JOIN}
ORDER BY a.total_value DESC`;
}

export function regressedSql(metric, hours) {
  const [, , col] = metricOf(metric);
  const n = hoursOf(hours);
  const recent = `i.start_time >= ${ago(n)}`;
  const previous = `i.start_time < ${ago(n)}`;
  const count = (when) => `SUM(CASE WHEN ${when} THEN rs.count_executions END)`;
  const value = (when) => (col ? weighted(col, when) : count(when));
  const worse = col ? '(a.recent_value - a.previous_value) * a.recent_executions' : 'a.recent_value - a.previous_value';
  return `SELECT TOP (25) a.query_id, t.query_sql_text, a.previous_executions, a.recent_executions, a.previous_value, a.recent_value
FROM (SELECT p.query_id, ${count(previous)} AS previous_executions, ${count(recent)} AS recent_executions,
        ${value(previous)} AS previous_value, ${value(recent)} AS recent_value
    ${STATS}
    WHERE i.start_time >= ${ago(2 * n)}
    GROUP BY p.query_id) AS a
${TEXT_JOIN}
WHERE a.recent_value > a.previous_value
ORDER BY ${worse} DESC`;
}

/** Piora em %; null quando não há base de comparação. */
export function regressionPercent(previous, recent) {
  if (previous == null || recent == null || !Number(previous)) return null;
  return (Number(recent) - Number(previous)) / Number(previous) * 100;
}

export const formatNumber = (v, scale = 1) => (v == null || v === '' || !Number.isFinite(Number(v)) ? '' : (Number(v) / scale).toLocaleString('pt-BR', { maximumFractionDigits: 2 }));

/** datetimeoffset do servidor (UTC) na hora deste computador. */
export function localTime(v) {
  const m = /^(\d{4}-\d\d-\d\d)[ T](\d\d:\d\d:\d\d)\S* ?([+-]\d\d:\d\d)$/.exec(String(v ?? ''));
  return m ? new Date(`${m[1]}T${m[2]}${m[3]}`).toLocaleString('pt-BR').replace(',', '') : String(v ?? '');
}

export function plansSql(queryId, hours) {
  const q = id(queryId, 'Consulta');
  return `SELECT p.plan_id, p.is_forced_plan, p.force_failure_count, p.last_force_failure_reason_desc, p.query_plan, a.executions, a.avg_duration, a.avg_rowcount
FROM sys.query_store_plan AS p
LEFT JOIN (SELECT rs.plan_id, SUM(rs.count_executions) AS executions, ${weighted('avg_duration')} AS avg_duration, ${weighted('avg_rowcount')} AS avg_rowcount
    FROM sys.query_store_runtime_stats AS rs
    JOIN sys.query_store_runtime_stats_interval AS i ON i.runtime_stats_interval_id = rs.runtime_stats_interval_id
    WHERE i.start_time >= ${ago(hoursOf(hours))}
    GROUP BY rs.plan_id) AS a ON a.plan_id = p.plan_id
WHERE p.query_id = ${q}
ORDER BY p.plan_id`;
}

const planProc = (proc, queryId, planId) => `EXEC ${proc} @query_id = ${id(queryId, 'Consulta')}, @plan_id = ${id(planId, 'Plano')}`;
export const forcePlanSql = (queryId, planId) => planProc('sp_query_store_force_plan', queryId, planId);
export const unforcePlanSql = (queryId, planId) => planProc('sp_query_store_unforce_plan', queryId, planId);
export const removeQuerySql = (queryId) => `EXEC sp_query_store_remove_query @query_id = ${id(queryId, 'Consulta')}`;

export const forceFailure = (p) => (Number(p.force_failure_count) > 0 ? `O plano forçado falhou ${p.force_failure_count} vez(es): ${p.last_force_failure_reason_desc || 'motivo não informado'}` : '');
