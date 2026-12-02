// Definições puras dos Relatórios Padrão (sem DOM): nomes, normalização, SQL e transformação das linhas em seções.
// Cada relatório: {id, title, level:'server'|'db', description, load(ctx) → [seção]}; ctx = {q(sql, db?) → Promise<linhas>, qa?, db, server}.
// Seções: {kind:'table', title, columns:[{key,title,fmt,align}], rows, expand?} | {kind:'pie'|'bars', title, items:[{label,value}]} |
//         {kind:'kv', title, items:[[k,v]]} | {kind:'note', text, level:'info'|'warn'}. Dono: ADMIN-SRV.
import { qs, qn } from '../sql.js';
import { isoToMs } from './server-pure.js';

export const NO_DATA = 'Sem dados disponíveis no casSQL para esta seção.';
const n = (v) => (v == null || v === '' ? 0 : Number(v));
const note = (text, level = 'info') => ({ kind: 'note', text, level });
const empty = (title, why = NO_DATA) => ({ kind: 'table', title, columns: [], rows: [], empty: why });
/** Executa uma consulta; se o casSQL não tiver a fonte (erro), devolve null para o relatório mostrar "sem dados". */
export const tryQ = async (ctx, sql, db) => { try { return await ctx.q(sql, db); } catch (e) { return { error: e }; } };
const ok = (r) => Array.isArray(r);

export const norm = (s) => String(s ?? '').normalize('NFD').replace(/[\u0300-\u036f]/g, '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();

export const pagesToKb = (pages) => n(pages) * 8;
export function fmtKb(kb) {
  const v = n(kb);
  if (v >= 1048576) return `${(v / 1048576).toLocaleString('pt-BR', { maximumFractionDigits: 2 })} GB`;
  if (v >= 1024) return `${(v / 1024).toLocaleString('pt-BR', { maximumFractionDigits: 2 })} MB`;
  return `${v.toLocaleString('pt-BR')} KB`;
}
const dateText = (v) => { const ms = isoToMs(v); return Number.isNaN(ms) ? (v ?? '') : new Date(ms).toLocaleString('pt-BR'); };

// ------------------------------------------------------------------------------------------------
// Modelos puros (testados)
// ------------------------------------------------------------------------------------------------
/** Linhas de sys.dm_db_partition_stats (+ objects/schemas/indexes) → linhas por tabela. */
export function tableUsage(partRows) {
  const m = new Map();
  for (const r of partRows) {
    const k = `${r.sch}.${r.tbl}`;
    const t = m.get(k) || { sch: r.sch, tbl: r.tbl, rows: 0, reserved: 0, data: 0, used: 0 };
    const idx = n(r.index_id);
    if (idx < 2) { t.rows += n(r.row_count); t.data += n(r.in_row_data_page_count) + n(r.lob_used_page_count) + n(r.row_overflow_used_page_count); }
    t.reserved += n(r.reserved_page_count);
    t.used += n(r.used_page_count);
    m.set(k, t);
  }
  return [...m.values()].map((t) => {
    const dataKb = pagesToKb(t.data), usedKb = pagesToKb(t.used), resKb = pagesToKb(t.reserved);
    return { name: `${t.sch}.${t.tbl}`, schema: t.sch, table: t.tbl, rows: t.rows, reservedKb: resKb, dataKb, indexKb: Math.max(0, usedKb - dataKb), unusedKb: Math.max(0, resKb - usedKb) };
  }).sort((a, b) => b.reservedKb - a.reservedKb || a.name.localeCompare(b.name));
}

/** Uso de disco do banco: arquivos (master_files, size em páginas de 8 KB), páginas por tabela e log (DBCC SQLPERF). */
export function diskUsage(files, tables, log) {
  const sum = (arr, k) => arr.reduce((s, x) => s + n(x[k]), 0);
  const dataFiles = files.filter((f) => f.type_desc !== 'LOG'), logFiles = files.filter((f) => f.type_desc === 'LOG');
  const dataSize = pagesToKb(sum(dataFiles, 'size')), logSize = pagesToKb(sum(logFiles, 'size'));
  const reserved = sum(tables, 'reservedKb'), data = sum(tables, 'dataKb'), index = sum(tables, 'indexKb'), unused = sum(tables, 'unusedKb');
  const free = Math.max(0, dataSize - reserved);
  const logUsedPct = log ? n(log['Log Space Used (%)']) : null;
  const logSizeKb = log ? n(log['Log Size (MB)']) * 1024 : logSize;
  const logUsed = logUsedPct == null ? null : logSizeKb * logUsedPct / 100;
  return {
    dataSize, logSize, reserved, data, index, unused, free,
    dataPie: [{ label: 'Dados', value: data }, { label: 'Índices', value: index }, { label: 'Reservado não usado', value: unused }, { label: 'Livre no arquivo', value: free }],
    logPie: logUsed == null ? [] : [{ label: 'Usado', value: logUsed }, { label: 'Livre', value: Math.max(0, logSizeKb - logUsed) }],
  };
}

/** Itens de dm_exec_query_stats ordenados por critério → top N com ms. */
export function topQueries(rows, by = 'avg', limit = 10) {
  const key = by === 'avg' ? 'avg_elapsed_time' : 'total_elapsed_time';
  return rows.map((r) => ({
    sample: String(r.sql_sample ?? '').replace(/\s+/g, ' ').trim(), execs: n(r.execution_count), avgMs: n(r.avg_elapsed_time) / 1000,
    totalMs: n(r.total_elapsed_time) / 1000, maxMs: n(r.max_elapsed_time) / 1000, rows: n(r.total_rows), last: r.last_execution_time,
  })).sort((a, b) => (key === 'avg_elapsed_time' ? b.avgMs - a.avgMs : b.totalMs - a.totalMs) || b.execs - a.execs).slice(0, limit);
}

// ------------------------------------------------------------------------------------------------
// Relatórios de servidor
// ------------------------------------------------------------------------------------------------
const C = (key, title, fmt = 'text', extra = {}) => ({ key, title, fmt, align: ['int', 'kb', 'ms', 'num', 'pct'].includes(fmt) ? 'right' : 'left', ...extra });
const QUERY_COLS = [C('sample', 'Consulta'), C('execs', 'Execuções', 'int'), C('avgMs', 'Tempo médio (ms)', 'ms'), C('totalMs', 'Duração total (ms)', 'ms'), C('maxMs', 'Máx. (ms)', 'ms'), C('rows', 'Linhas', 'int'), C('last', 'Última execução', 'date')];
const STATS_SQL = 'SELECT sql_sample, execution_count, avg_elapsed_time, total_elapsed_time, max_elapsed_time, total_rows, last_execution_time FROM sys.dm_exec_query_stats';

async function queryReport(ctx, by, title) {
  const r = await tryQ(ctx, STATS_SQL);
  if (!ok(r)) return [empty(title)];
  return [note('O casSQL registra só a duração (tempo decorrido) em sys.dm_exec_query_stats: não separa CPU de E/S. A ordenação usa a duração.', 'info'),
    { kind: 'table', title, columns: QUERY_COLS, rows: topQueries(r, by, 25), empty: 'Nenhuma consulta registrada ainda.' }];
}

async function dashboard(ctx) {
  const [info] = (await tryQ(ctx, `SELECT CAST(SERVERPROPERTY('ServerName') AS NVARCHAR(256)) AS nm, CAST(SERVERPROPERTY('Edition') AS NVARCHAR(128)) AS ed, CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(64)) AS ver,
    CAST(SERVERPROPERTY('Collation') AS NVARCHAR(128)) AS col, DATEDIFF(SECOND, (SELECT sqlserver_start_time FROM sys.dm_os_sys_info), SYSDATETIME()) AS up,
    (SELECT cpu_count FROM sys.dm_os_sys_info) AS cpus, (SELECT physical_memory_kb FROM sys.dm_os_sys_info) AS mem,
    (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE is_user_process = 1) AS sessions, (SELECT COUNT(*) FROM sys.dm_exec_requests) AS requests`)) ?? [];
  const dbs = await tryQ(ctx, `SELECT d.name, d.state_desc, d.recovery_model_desc, d.compatibility_level, SUM(CAST(mf.size AS BIGINT)) AS pages
    FROM sys.databases d LEFT JOIN sys.master_files mf ON mf.database_id = d.database_id GROUP BY d.name, d.state_desc, d.recovery_model_desc, d.compatibility_level ORDER BY d.name`);
  const out = [];
  if (info) {
    const up = n(info.up), d = Math.floor(up / 86400), h = Math.floor(up % 86400 / 3600), m = Math.floor(up % 3600 / 60);
    out.push({ kind: 'kv', title: 'Servidor', items: [['Nome', info.nm], ['Edição', info.ed], ['Versão', info.ver], ['Agrupamento', info.col], ['Tempo de atividade', `${d}d ${h}h ${m}min`],
      ['Processadores', info.cpus], ['Memória física', fmtKb(n(info.mem))], ['Sessões de usuário', info.sessions], ['Pedidos em execução', info.requests]] });
  }
  out.push(ok(dbs) ? { kind: 'table', title: 'Bancos de dados', columns: [C('name', 'Banco de dados'), C('state_desc', 'Estado'), C('recovery_model_desc', 'Modelo de recuperação'), C('compatibility_level', 'Nível de compatibilidade', 'int'), C('sizeKb', 'Tamanho (arquivos)', 'kb')],
    rows: dbs.map((r) => ({ ...r, sizeKb: pagesToKb(r.pages) })), empty: 'Nenhum banco de dados.' } : empty('Bancos de dados'));
  if (ok(dbs)) out.push({ kind: 'bars', title: 'Tamanho dos bancos de dados', unit: 'kb', items: dbs.map((r) => ({ label: r.name, value: pagesToKb(r.pages) })) });
  return out;
}

async function configHistory(ctx) {
  const r = await tryQ(ctx, "SELECT name, value, value_in_use, is_dynamic FROM sys.configurations WHERE value <> value_in_use ORDER BY name");
  return [note('O casSQL não mantém o rastreamento padrão (default trace): o histórico de alterações de configuração não está disponível. Abaixo, as opções alteradas que ainda não estão em vigor.', 'warn'),
    ok(r) ? { kind: 'table', title: 'Alterações de configuração pendentes', columns: [C('name', 'Opção'), C('value', 'Valor configurado', 'int'), C('value_in_use', 'Valor em uso', 'int'), C('dyn', 'Dinâmica')],
      rows: r.map((x) => ({ ...x, dyn: n(x.is_dynamic) ? 'Sim' : 'Não (requer reinicialização)' })), empty: 'Nenhuma alteração pendente: valores configurados e em uso são iguais.' } : empty('Alterações pendentes')];
}

async function logonStats(ctx) {
  const by = await tryQ(ctx, `SELECT login_name, COUNT(*) AS sessions, COUNT(DISTINCT host_name) AS hosts, MAX(login_time) AS last_login FROM sys.dm_exec_sessions WHERE is_user_process = 1 GROUP BY login_name ORDER BY sessions DESC`);
  const [tot] = (await tryQ(ctx, 'SELECT @@CONNECTIONS AS conns, @@TOTAL_ERRORS AS errs')) ?? [];
  return [{ kind: 'kv', title: 'Totais desde a inicialização', items: [['Tentativas de conexão (@@CONNECTIONS)', tot?.conns ?? '—'], ['Erros (@@TOTAL_ERRORS)', tot?.errs ?? '—']] },
    note('O casSQL não registra logons com falha por logon; só as sessões abertas agora.', 'info'),
    ok(by) ? { kind: 'table', title: 'Sessões abertas por logon', columns: [C('login_name', 'Logon'), C('sessions', 'Sessões', 'int'), C('hosts', 'Hosts', 'int')], rows: by, empty: 'Sem sessões.' } : empty('Sessões por logon')];
}

async function memory(ctx) {
  const pm = (await tryQ(ctx, 'SELECT * FROM sys.dm_os_process_memory')), sm = (await tryQ(ctx, 'SELECT * FROM sys.dm_os_sys_memory'));
  const cfg = await tryQ(ctx, "SELECT name, value, value_in_use FROM sys.configurations WHERE name IN (N'min server memory (MB)', N'max server memory (MB)')");
  const kv = (title, r, map) => (ok(r) && r[0] ? { kind: 'kv', title, items: map.map(([k, f, fmt]) => [k, fmt === 'kb' ? fmtKb(r[0][f]) : r[0][f]]) } : empty(title));
  return [kv('Memória do processo do servidor', pm, [['Memória física em uso', 'physical_memory_in_use_kb', 'kb'], ['Espaço de endereço comprometido', 'virtual_address_space_committed_kb', 'kb'], ['Espaço de endereço reservado', 'virtual_address_space_reserved_kb', 'kb'], ['Falhas de página', 'page_fault_count'], ['Utilização de memória (%)', 'memory_utilization_percentage']]),
    kv('Memória do sistema', sm, [['Memória física total', 'total_physical_memory_kb', 'kb'], ['Memória física disponível', 'available_physical_memory_kb', 'kb'], ['Arquivo de paginação total', 'total_page_file_kb', 'kb'], ['Estado da memória', 'system_memory_state_desc']]),
    ok(cfg) ? { kind: 'table', title: 'Configuração de memória', columns: [C('name', 'Opção'), C('value', 'Configurado', 'int'), C('value_in_use', 'Em uso', 'int')], rows: cfg, empty: NO_DATA } : empty('Configuração de memória'),
    ...(ok(sm) && sm[0] && ok(pm) && pm[0] ? [{ kind: 'pie', title: 'Memória física', items: [{ label: 'Em uso pelo servidor', value: n(pm[0].physical_memory_in_use_kb) }, { label: 'Disponível', value: n(sm[0].available_physical_memory_kb) }] }] : [])];
}

const SESS_COLS = [C('session_id', 'Sessão', 'int'), C('login_name', 'Logon'), C('host_name', 'Host'), C('program_name', 'Aplicativo'), C('db', 'Banco de dados'), C('status', 'Status'), C('login', 'Início da sessão', 'date'), C('memory_usage', 'Memória (páginas)', 'int')];
const SESS_SQL = 'SELECT s.session_id, s.login_name, s.host_name, s.program_name, DB_NAME(s.database_id) AS db, s.status, s.login_time AS login, s.memory_usage, s.cpu_time, s.total_elapsed_time FROM sys.dm_exec_sessions s WHERE s.is_user_process = 1';

async function allSessions(ctx) {
  const r = await tryQ(ctx, SESS_SQL + ' ORDER BY s.session_id');
  return [ok(r) ? { kind: 'table', title: 'Todas as sessões', columns: SESS_COLS, rows: r, empty: 'Nenhuma sessão de usuário.' } : empty('Todas as sessões')];
}
async function topSessions(ctx) {
  const r = await tryQ(ctx, SESS_SQL + ' ORDER BY s.memory_usage DESC, s.session_id');
  return [note('Ordenadas por uso de memória; o casSQL não informa CPU nem E/S por sessão.', 'info'), ok(r) ? { kind: 'table', title: 'Principais sessões', columns: SESS_COLS, rows: r.slice(0, 25), empty: 'Nenhuma sessão de usuário.' } : empty('Principais sessões')];
}
async function topConnections(ctx) {
  const r = await tryQ(ctx, 'SELECT client_net_address, COUNT(*) AS conns, SUM(num_reads) AS reads, SUM(num_writes) AS writes, MIN(connect_time) AS first_conn FROM sys.dm_exec_connections GROUP BY client_net_address ORDER BY conns DESC');
  return [ok(r) ? { kind: 'table', title: 'Principais conexões', columns: [C('client_net_address', 'Endereço do cliente'), C('conns', 'Conexões', 'int'), C('reads', 'Leituras', 'int'), C('writes', 'Gravações', 'int'), C('first_conn', 'Primeira conexão', 'date')], rows: r, empty: 'Sem conexões.' } : empty('Principais conexões')];
}
const TXN_SQL = `SELECT t.transaction_id, t.name, t.transaction_begin_time AS begin_time, DATEDIFF(SECOND, t.transaction_begin_time, SYSDATETIME()) AS age_s, st.session_id, s.login_name
  FROM sys.dm_tran_active_transactions t LEFT JOIN sys.dm_tran_session_transactions st ON st.transaction_id = t.transaction_id LEFT JOIN sys.dm_exec_sessions s ON s.session_id = st.session_id ORDER BY t.transaction_begin_time`;
export const TXN_COLS = [C('transaction_id', 'Transação', 'int'), C('name', 'Nome'), C('begin_time', 'Início', 'date'), C('age_s', 'Idade (s)', 'int'), C('session_id', 'Sessão', 'int'), C('login_name', 'Logon')];
async function activeTxns(ctx) {
  const r = await tryQ(ctx, TXN_SQL);
  return [ok(r) ? { kind: 'table', title: 'Todas as transações ativas', columns: TXN_COLS, rows: r, empty: 'Nenhuma transação ativa.' } : empty('Transações ativas')];
}
async function batchStats(ctx) {
  const [t] = (await tryQ(ctx, 'SELECT COUNT(*) AS batches, ISNULL(SUM(CAST(execution_count AS BIGINT)), 0) AS execs, ISNULL(SUM(CAST(total_elapsed_time AS BIGINT)), 0) AS total_us, ISNULL(SUM(CAST(total_rows AS BIGINT)), 0) AS total_rows FROM sys.dm_exec_query_stats')) ?? [];
  const pc = await tryQ(ctx, 'SELECT object_name, counter_name, instance_name, cntr_value FROM sys.dm_os_performance_counters ORDER BY object_name, counter_name');
  return [t ? { kind: 'kv', title: 'Lotes distintos registrados', items: [['Lotes distintos', t.batches], ['Execuções', t.execs], ['Tempo total (ms)', (n(t.total_us) / 1000).toLocaleString('pt-BR')], ['Linhas retornadas', t.total_rows], ['Duração média por execução (ms)', n(t.execs) ? (n(t.total_us) / n(t.execs) / 1000).toLocaleString('pt-BR', { maximumFractionDigits: 3 }) : '—']] } : empty('Estatísticas de lote'),
    ok(pc) ? { kind: 'table', title: 'Contadores de desempenho', columns: [C('object_name', 'Objeto'), C('counter_name', 'Contador'), C('instance_name', 'Instância'), C('cntr_value', 'Valor', 'int')], rows: pc, empty: NO_DATA } : empty('Contadores de desempenho')];
}
async function serverStatus(ctx) {
  const d = await tryQ(ctx, 'SELECT name, state_desc, user_access_desc, is_read_only FROM sys.databases ORDER BY name');
  const e = await tryQ(ctx, 'SELECT name, protocol_desc, type_desc, state_desc FROM sys.endpoints');
  return [ok(d) ? { kind: 'table', title: 'Bancos de dados', columns: [C('name', 'Banco de dados'), C('state_desc', 'Estado'), C('user_access_desc', 'Acesso do usuário'), C('ro', 'Somente leitura')], rows: d.map((r) => ({ ...r, ro: n(r.is_read_only) ? 'Sim' : 'Não' })), empty: NO_DATA } : empty('Bancos de dados'),
    ok(e) ? { kind: 'table', title: 'Pontos de extremidade', columns: [C('name', 'Nome'), C('protocol_desc', 'Protocolo'), C('type_desc', 'Tipo'), C('state_desc', 'Estado')], rows: e, empty: NO_DATA } : empty('Pontos de extremidade')];
}
const noSource = (title, why) => async () => [note(why, 'warn'), empty(title)];

export const SERVER_REPORTS = [
  { id: 'dashboard', title: 'Painel do Servidor', description: 'Visão geral do servidor, bancos de dados e atividade.', load: dashboard },
  { id: 'config-history', title: 'Histórico de Alterações de Configuração', description: 'Alterações de configuração do servidor.', load: configHistory },
  { id: 'schema-history-srv', title: 'Histórico de Alterações de Esquema', description: 'Alterações de esquema registradas pelo servidor.', load: noSource('Alterações de esquema', 'O casSQL não mantém o rastreamento padrão (default trace). Veja o relatório "Alterações de Esquema" de cada banco, baseado em sys.objects.modify_date.') },
  { id: 'logon-stats', title: 'Estatísticas de Logon', description: 'Conexões e sessões por logon.', load: logonStats },
  { id: 'memory', title: 'Consumo de Memória', description: 'Memória do processo e do sistema.', load: memory },
  { id: 'act-txns', title: 'Estatísticas de Atividades - Todas as Transações Ativas', description: 'Transações abertas no servidor.', load: activeTxns },
  { id: 'act-sessions', title: 'Estatísticas de Atividades - Todas as Sessões', description: 'Todas as sessões de usuário.', load: allSessions },
  { id: 'act-top-sessions', title: 'Estatísticas de Atividades - Principais Sessões', description: 'Sessões que mais consomem memória.', load: topSessions },
  { id: 'act-top-conns', title: 'Estatísticas de Atividades - Principais Conexões', description: 'Conexões por endereço de cliente.', load: topConnections },
  { id: 'perf-avg-cpu', title: 'Desempenho - Consultas Principais por Tempo Médio de CPU', description: 'Consultas com maior duração média.', load: (c) => queryReport(c, 'avg', 'Consultas por duração média') },
  { id: 'perf-total-cpu', title: 'Desempenho - Consultas Principais por Total de CPU', description: 'Consultas com maior duração total.', load: (c) => queryReport(c, 'total', 'Consultas por duração total') },
  { id: 'perf-avg-io', title: 'Desempenho - Consultas Principais por Média de E/S', description: 'Consultas com maior E/S média.', load: noSource('Consultas por E/S média', 'sys.dm_exec_query_stats do casSQL não tem colunas de leituras/gravações lógicas.') },
  { id: 'perf-total-io', title: 'Desempenho - Consultas Principais por Total de E/S', description: 'Consultas com maior E/S total.', load: noSource('Consultas por E/S total', 'sys.dm_exec_query_stats do casSQL não tem colunas de leituras/gravações lógicas.') },
  { id: 'perf-batch', title: 'Desempenho - Estatísticas de Lote', description: 'Lotes executados e contadores de desempenho.', load: batchStats },
  { id: 'perf-objects', title: 'Desempenho - Estatísticas de Execução de Objetos', description: 'Execuções por objeto.', load: noSource('Execução de objetos', 'O casSQL não tem sys.dm_exec_procedure_stats; use "Consultas Principais" para ver os lotes EXEC executados.') },
  { id: 'status', title: 'Status do Servidor', description: 'Bancos de dados e pontos de extremidade.', load: serverStatus },
];

export { C, note, empty, ok, n, dateText, STATS_SQL, qs, qn };
