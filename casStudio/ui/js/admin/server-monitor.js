// Monitor de Atividades (SSMS: Visão Geral + Processos, Esperas de Recursos, E/S de Arquivo de Dados, Consultas Caras). Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, select, toolbar, contextMenu, errText } from '../ui.js';
import { perSecond, batchRate, cpuEstimate, aggregateWaits, waitDeltas, headBlockers, fmtNum, isoToMs, textForHandle } from './server-pure.js';
import { lineChart, section, fgrid, saveCsv, serverLabel, ownConnection } from './server-ui.js';
import { killProcess, processDetails } from './server-proc.js';

const INTERVALS = [[1, '1 segundo'], [5, '5 segundos'], [10, '10 segundos'], [30, '30 segundos'], [60, '1 minuto']];

const SQL_OVERVIEW = `SELECT
 (SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id <> @@SPID) AS active_requests,
 (SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id <> @@SPID AND (wait_type IS NOT NULL OR blocking_session_id > 0)) AS waiting,
 (SELECT ISNULL(SUM(CAST(num_of_bytes_read AS BIGINT) + CAST(num_of_bytes_written AS BIGINT)), 0) FROM sys.dm_io_virtual_file_stats(NULL, NULL)) AS io_bytes,
 (SELECT ISNULL(SUM(cntr_value), 0) FROM sys.dm_os_performance_counters WHERE counter_name LIKE N'Batch Requests/sec%') AS batch_counter,
 (SELECT ISNULL(SUM(CAST(execution_count AS BIGINT)), 0) FROM sys.dm_exec_query_stats) AS stats_exec,
 (SELECT cpu_count FROM sys.dm_os_sys_info) AS cpu_count;`;
const SQL_PROCESSES = `SELECT s.session_id, s.login_name, DB_NAME(ISNULL(r.database_id, s.database_id)) AS db, COALESCE(r.status, s.status) AS task_state,
 r.command, s.program_name, r.wait_time, r.wait_type, r.blocking_session_id, s.memory_usage, s.host_name, r.sql_handle
 FROM sys.dm_exec_sessions s LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id
 WHERE s.is_user_process = 1 AND s.session_id <> @@SPID ORDER BY s.session_id;`;
const SQL_WAITS = 'SELECT wait_type, waiting_tasks_count, wait_time_ms, signal_wait_time_ms FROM sys.dm_os_wait_stats;';
const SQL_IO = `SELECT DB_NAME(vfs.database_id) AS db, mf.name AS file_name, mf.physical_name, vfs.database_id, vfs.file_id, vfs.num_of_reads, vfs.num_of_writes,
 vfs.num_of_bytes_read, vfs.num_of_bytes_written, vfs.io_stall_read_ms, vfs.io_stall_write_ms
 FROM sys.dm_io_virtual_file_stats(NULL, NULL) vfs JOIN sys.master_files mf ON mf.database_id = vfs.database_id AND mf.file_id = vfs.file_id;`;
const SQL_STATS = `SELECT sql_hash, sql_sample, execution_count, total_elapsed_time, avg_elapsed_time, max_elapsed_time, total_rows, last_execution_time
 FROM sys.dm_exec_query_stats ORDER BY total_elapsed_time DESC;`;
const SQL_ACTIVE = `SELECT r.session_id, r.request_id, DB_NAME(r.database_id) AS db, r.command, r.status, r.total_elapsed_time, r.cpu_time, r.logical_reads,
 r.wait_type, r.blocking_session_id, r.sql_handle FROM sys.dm_exec_requests r WHERE r.session_id <> @@SPID ORDER BY r.total_elapsed_time DESC;`;

const n = (v) => (v == null || v === '' ? 0 : Number(v));
const rowsOf = (res, i) => {
  const r = res.results?.[i];
  if (!r) return [];
  return (r.rows || []).map((row) => Object.fromEntries(r.columns.map((c, j) => [c.name, row[j]])));
};

export async function activityMonitor(s) {
  const doc = studio.openDocument({
    id: `activity-monitor:${s.id ?? s.name}`, title: `Monitor de Atividades - ${serverLabel(s)}`, icon: 'activity',
    render: (c, d) => mount(c, d, s), onClose: () => doc?.teardown?.(),
  });
  return doc;
}

function mount(container, doc, s) {
  let conn = s.conn, handle = null, timer = 0, busy = false, paused = false, stopped = false, interval = 5, lastErr = null, procSec = null;
  const prev = { t: 0, over: null, waits: null, io: null, stats: null };
  const t0 = Date.now(), base = new Map(); // sql_hash → execution_count na 1ª vez em que foi visto
  const charts = {
    cpu: lineChart({ title: '% Tempo do Processador (estimado)', color: '--accent', fixedMax: 100, unit: '%', note: 'Estimado: pedidos ativos ÷ processadores. O casSQL não expõe o uso real de CPU.' }),
    wait: lineChart({ title: 'Tarefas em Espera', color: '--warn', digits: 0, note: 'Pedidos com espera ou bloqueados' }),
    io: lineChart({ title: 'E/S do Banco de Dados (MB/s)', color: '--ok', unit: 'MB/s', minMax: 0.01, digits: 2, note: '' }),
    batch: lineChart({ title: 'Solicitações em Lotes/s', color: '--accent', unit: '/s', digits: 1, note: '' }),
  };
  const ovGrid = h('div', { class: 'adm-charts' }, Object.values(charts).map((c) => c.el));

  const procGrid = fgrid([
    { key: 'session_id', title: 'ID da Sessão', width: 80, align: 'right', filter: true },
    { key: 'login_name', title: 'Logon', width: 90, filter: true }, { key: 'db', title: 'Banco de Dados', width: 110, filter: true },
    { key: 'task_state', title: 'Status da Tarefa', width: 100, filter: true }, { key: 'command', title: 'Comando', width: 110, filter: true },
    { key: 'program_name', title: 'Aplicativo', width: 130, filter: true }, { key: 'wait_time', title: 'Tempo de Espera (ms)', width: 110, align: 'right' },
    { key: 'wait_type', title: 'Tipo de Espera', width: 110, filter: true }, { key: 'wait_resource', title: 'Recurso de Espera', width: 110 },
    { key: 'blocking_session_id', title: 'Bloqueado Por', width: 90, align: 'right', filter: true, render: (r) => (n(r.blocking_session_id) > 0 ? r.blocking_session_id : '') },
    { key: 'head', title: 'Bloqueio Inicial', width: 90, filter: true }, { key: 'mem_kb', title: 'Uso de Memória (KB)', width: 110, align: 'right' },
    { key: 'host_name', title: 'Nome do Host', width: 110, filter: true },
  ], {
    rowKey: (r) => r.session_id, sort: { key: 'session_id', dir: 'asc' }, empty: 'Nenhuma sessão de usuário além do monitor.',
    onDblClick: (r) => processDetails(s, r, { onKill: kill }),
    onContext: (e, r) => contextMenu(e, [
      { text: 'Detalhes...', icon: 'properties', onClick: () => processDetails(s, r, { onKill: kill }) },
      { text: 'Encerrar Processo', icon: 'delete', onClick: () => kill(r) },
      '-', { text: 'Rastrear Processo no Profiler', icon: 'stats', onClick: () => studio.invoke('./admin/server.js', 'xeventProfiler', s, { session: Number(r.session_id) }) }]),
    onRender: (v, t) => procSec?.setSummary(`(${v === t ? t : `${v} de ${t}`} sessões)`),
  });
  const waitGrid = fgrid([
    { key: 'category', title: 'Categoria de Espera', width: 180 }, { key: 'msPerSec', title: 'Tempo de Espera (ms/s)', width: 140, align: 'right', render: (r) => fmtNum(r.msPerSec, 1) },
    { key: 'cumulativeSec', title: 'Tempo de Espera Cumulativo (s)', width: 180, align: 'right', render: (r) => fmtNum(r.cumulativeSec, 1) },
    { key: 'tasksPerSec', title: 'Tarefas em Espera Recentes (/s)', width: 190, align: 'right', render: (r) => fmtNum(r.tasksPerSec, 2) },
    { key: 'cumulativeCount', title: 'Contagem Cumulativa de Espera', width: 190, align: 'right', render: (r) => fmtNum(r.cumulativeCount) },
  ], { rowKey: (r) => r.category, limit: 100, sort: null, empty: 'Sem dados de esperas.' });
  const ioGrid = fgrid([
    { key: 'db', title: 'Banco de Dados', width: 120, filter: true }, { key: 'file_name', title: 'Nome do Arquivo', width: 150 },
    { key: 'readMBs', title: 'MB/s Lidos', width: 90, align: 'right', render: (r) => fmtNum(r.readMBs, 3) }, { key: 'writeMBs', title: 'MB/s Gravados', width: 100, align: 'right', render: (r) => fmtNum(r.writeMBs, 3) },
    { key: 'respMs', title: 'Tempo de Resposta (ms)', width: 140, align: 'right', render: (r) => fmtNum(r.respMs, 1) }, { key: 'physical_name', title: 'Caminho', tip: (r) => r.physical_name },
  ], { rowKey: (r) => `${r.database_id}:${r.file_id}`, limit: 300, empty: 'Sem arquivos de dados.' });
  const recentGrid = fgrid([
    { key: 'sql_sample', title: 'Consulta', width: 380, tip: (r) => r.sql_sample, render: (r) => String(r.sql_sample).replace(/\s+/g, ' ').slice(0, 200) },
    { key: 'perMin', title: 'Execuções/min', width: 100, align: 'right', render: (r) => fmtNum(r.perMin, 2) }, { key: 'avgMs', title: 'Tempo Médio (ms)', width: 110, align: 'right', render: (r) => fmtNum(r.avgMs, 2) },
    { key: 'totalMs', title: 'Duração Total (ms)', width: 120, align: 'right', render: (r) => fmtNum(r.totalMs, 1) }, { key: 'execs', title: 'Execuções', width: 80, align: 'right' },
    { key: 'total_rows', title: 'Linhas', width: 70, align: 'right' }, { key: 'last', title: 'Última Execução', width: 150 },
  ], {
    rowKey: (r) => r.sql_hash, limit: 100, sort: { key: 'totalMs', dir: 'desc' }, empty: 'Nenhuma consulta registrada em sys.dm_exec_query_stats.',
    onDblClick: (r) => editText(r),
    onContext: (e, r) => contextMenu(e, [{ text: 'Editar Texto da Consulta', icon: 'edit', onClick: () => editText(r) }]),
  });
  const activeGrid = fgrid([
    { key: 'session_id', title: 'ID da Sessão', width: 80, align: 'right' }, { key: 'db', title: 'Banco de Dados', width: 110, filter: true }, { key: 'command', title: 'Comando', width: 100, filter: true },
    { key: 'total_elapsed_time', title: 'Duração (ms)', width: 100, align: 'right' }, { key: 'cpu_time', title: 'CPU (ms)', width: 80, align: 'right' },
    { key: 'logical_reads', title: 'Leituras Lógicas', width: 110, align: 'right' }, { key: 'wait_type', title: 'Tipo de Espera', width: 110 },
    { key: 'text', title: 'Consulta', tip: (r) => r.text, render: (r) => (r.text ? String(r.text).replace(/\s+/g, ' ').slice(0, 200) : '(texto indisponível no casSQL)') },
  ], {
    rowKey: (r) => `${r.session_id}:${r.request_id}`, limit: 100, sort: { key: 'total_elapsed_time', dir: 'desc' }, empty: 'Nenhuma consulta em execução no momento.',
    onContext: (e, r) => contextMenu(e, [{ text: 'Encerrar Processo', icon: 'delete', onClick: () => kill(r) },
      ...(r.text ? [{ text: 'Editar Texto da Consulta', icon: 'edit', onClick: () => studio.openQuery({ server: s, db: r.db || undefined, text: r.text }) }] : [])]),
  });

  procSec = section('Processos', procGrid.el, { onToggle: () => tick(true) });
  const waitSec = section('Esperas de Recursos', waitGrid.el, { open: false, onToggle: () => tick(true) });
  const ioSec = section('E/S de Arquivo de Dados', ioGrid.el, { open: false, onToggle: () => tick(true) });
  const recentSec = section('Consultas Caras Recentes', recentGrid.el, { open: false, onToggle: () => tick(true) });
  const activeSec = section('Consultas Caras Ativas', activeGrid.el, { open: false, onToggle: () => tick(true) });
  const ovSec = section('Visão Geral', ovGrid, { onToggle: () => requestAnimationFrame(() => Object.values(charts).forEach((c) => c.draw())) });

  const status = h('span', { class: 'adm-dim', style: 'margin-left:8px' }, 'Carregando...');
  const intSel = select(INTERVALS, interval, { title: 'Intervalo de atualização', onchange: (e) => { interval = Number(e.target.value); schedule(); } });
  const pauseBtn = h('button', { class: 'btn', onclick: () => { paused = !paused; pauseBtn.replaceChildren(icon(paused ? 'execute' : 'stop'), paused ? ' Continuar' : ' Pausar'); if (paused) clearTimeout(timer); else tick(true); } }, icon('stop'), ' Pausar');
  const bar = h('div', { class: 'adm-mon-bar' }, h('label', { class: 'lbl' }, 'Intervalo de atualização:'), intSel, pauseBtn,
    h('button', { class: 'btn', onclick: () => tick(true) }, icon('refresh'), ' Atualizar'),
    h('button', { class: 'btn', onclick: () => { procGrid.clearFilters(); } }, 'Limpar Filtros'),
    h('button', { class: 'btn', title: 'Exportar a grade Processos para CSV', onclick: () => saveCsv('processos.csv', procGrid.visible().length ? Object.keys(procGrid.visible()[0]).filter((k) => k !== 'sql_handle') : [], procGrid.visible().map((r) => Object.keys(r).filter((k) => k !== 'sql_handle').map((k) => r[k]))).catch((e) => status.replaceChildren(errText(e))) }, icon('save'), ' Exportar'),
    status);
  container.append(h('div', { class: 'adm-mon' }, bar, h('div', { class: 'adm-mon-scroll' }, ovSec.el, procSec.el, waitSec.el, ioSec.el, recentSec.el, activeSec.el)));

  async function kill(r) { if (await killProcess(s, r.session_id)) tick(true); return true; }
  function editText(r) {
    if (String(r.sql_sample).length >= 512) studio.status('Texto truncado em 512 caracteres pelo casSQL.', 'info');
    return studio.openQuery({ server: s, text: r.sql_sample });
  }

  async function sample() {
    const open = { proc: procSec.isOpen(), waits: waitSec.isOpen(), io: ioSec.isOpen(), recent: recentSec.isOpen(), active: activeSec.isOpen() };
    const stmts = [SQL_OVERVIEW]; const idx = {};
    const add = (k, q) => { idx[k] = stmts.length; stmts.push(q); };
    if (open.proc) add('proc', SQL_PROCESSES);
    add('waits', SQL_WAITS); add('io', SQL_IO);
    if (open.recent) add('stats', SQL_STATS);
    if (open.active) add('active', SQL_ACTIVE);
    const res = await studio.exec(s, stmts.join('\n'), { conn });
    const now = Date.now(), dt = prev.t ? now - prev.t : 0;
    const ov = rowsOf(res, 0)[0] || {};
    const cur = { counter: n(ov.batch_counter), stats: n(ov.stats_exec), io: n(ov.io_bytes) };
    charts.cpu.push(cpuEstimate(n(ov.active_requests), n(ov.cpu_count)));
    charts.wait.push(n(ov.waiting));
    if (prev.over) {
      charts.io.push(perSecond(prev.over.io, cur.io, dt) / 1048576);
      const b = batchRate(prev.over, cur, dt);
      charts.batch.push(b.value);
      charts.batch.setNote(b.estimated ? 'Estimado pela variação de execuções em sys.dm_exec_query_stats (o contador Batch Requests/sec não é alimentado)' : 'Contador Batch Requests/sec');
    } else { charts.io.push(0); charts.batch.push(0); }
    charts.io.setNote(cur.io === 0 ? 'O servidor não registra E/S de arquivo (contadores em 0)' : 'Variação de sys.dm_io_virtual_file_stats');
    prev.over = cur; prev.t = now;

    if (open.proc) {
      const rows = rowsOf(res, idx.proc), heads = headBlockers(rows);
      procGrid.setRows(rows.map((r) => ({ ...r, wait_resource: '', head: heads.has(n(r.session_id)) ? 'Sim' : '', mem_kb: n(r.memory_usage) * 8 })));
    }
    const waits = aggregateWaits(rowsOf(res, idx.waits));
    waitGrid.setRows(waitDeltas(prev.waits, waits, dt));
    prev.waits = waits;
    const ioRows = rowsOf(res, idx.io), pio = prev.io;
    ioGrid.setRows(ioRows.map((r) => {
      const p = pio?.get(`${r.database_id}:${r.file_id}`);
      const ops = p ? n(r.num_of_reads) - n(p.num_of_reads) + n(r.num_of_writes) - n(p.num_of_writes) : 0;
      const stall = p ? n(r.io_stall_read_ms) - n(p.io_stall_read_ms) + n(r.io_stall_write_ms) - n(p.io_stall_write_ms) : 0;
      return { ...r, readMBs: p ? perSecond(p.num_of_bytes_read, r.num_of_bytes_read, dt) / 1048576 : 0, writeMBs: p ? perSecond(p.num_of_bytes_written, r.num_of_bytes_written, dt) / 1048576 : 0, respMs: ops > 0 ? stall / ops : 0 };
    }));
    prev.io = new Map(ioRows.map((r) => [`${r.database_id}:${r.file_id}`, r]));
    let stats = null;
    if (open.recent) {
      stats = rowsOf(res, idx.stats);
      const mins = Math.max((now - t0) / 60000, 1 / 60);
      for (const r of stats) if (!base.has(r.sql_hash)) base.set(r.sql_hash, prev.stats ? 0 : n(r.execution_count));
      recentGrid.setRows(stats.map((r) => ({ ...r, execs: n(r.execution_count), perMin: (n(r.execution_count) - base.get(r.sql_hash)) / mins, avgMs: n(r.avg_elapsed_time) / 1000, totalMs: n(r.total_elapsed_time) / 1000, last: r.last_execution_time ? new Date(isoToMs(r.last_execution_time)).toLocaleString('pt-BR') : '' })));
      prev.stats = true;
    }
    if (open.active) {
      const act = rowsOf(res, idx.active);
      if (!stats) stats = (await studio.query(s, 'SELECT sql_sample FROM sys.dm_exec_query_stats', { conn }).catch(() => []));
      activeGrid.setRows(act.map((r) => ({ ...r, text: textForHandle(r.sql_handle, stats) })));
    }
  }

  function schedule() { clearTimeout(timer); if (!stopped && !paused) timer = setTimeout(() => tick(false), interval * 1000); }
  async function tick(now) {
    if (stopped) return;
    if (!now && !container.offsetParent) return schedule(); // aba oculta: não consulta o servidor
    if (busy) return;
    busy = true; clearTimeout(timer);
    try {
      await sample();
      lastErr = null;
      status.textContent = `Atualizado às ${new Date().toLocaleTimeString('pt-BR')}`;
    } catch (e) {
      lastErr = errText(e);
      status.textContent = `Falha ao atualizar: ${lastErr}`;
    } finally { busy = false; schedule(); }
  }

  doc.onActivate = () => tick(true);
  doc.teardown = () => {
    stopped = true; clearTimeout(timer);
    Object.values(charts).forEach((c) => c.destroy());
    handle?.release();
  };
  (async () => {
    handle = await ownConnection(s, 'cas Activity Monitor');
    conn = handle.conn;
    if (stopped) { doc.teardown(); return; }
    tick(true);
  })();
}
