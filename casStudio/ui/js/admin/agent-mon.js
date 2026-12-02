// Visualizador do Log de Trabalho e Monitor de Atividade de Trabalho (documentos com abas).
import { studio } from '../studio.js';
import { qs } from '../sql.js';
import { confirmBox, showError, toast, contextMenu, downloadText, splitter, errText } from '../ui.js';
import { h, icon, clear, input, select, rowsOf, num, str } from './security-ui.js';
import * as A from './agent-sql.js';
import { groupRuns, filterRuns, historyCsv, activityRow, runWhen } from './agent-sql.js';

const MSDB = 'msdb';

// ---------------------------------------------------------------------------------------------
// Histórico: agrupa as linhas de sysjobhistory em execuções (etapas + resultado do trabalho)
// ---------------------------------------------------------------------------------------------
const statusIcon = (st) => icon(st === 1 ? 'ok' : st === 0 ? 'error' : st === 2 ? 'warning' : 'info');

export async function jobHistory(s, job = null) {
  return studio.openDocument({
    id: `agent-history:${s.id}`, title: `Visualizador do Log de Trabalho - ${s.name}`, icon: 'log',
    render: (container) => buildHistory(container, s, job),
  });
}

function buildHistory(container, s, initialJob) {
  const st = { job: initialJob, runs: [], open: new Set(), sel: null, jobs: [] };
  const from = h('input', { class: 'inp', type: 'date' }), to = h('input', { class: 'inp', type: 'date' });
  const result = select([['', 'Todos os resultados'], ['ok', 'Somente êxito'], ['fail', 'Somente falha']], '');
  const nameF = input('', { placeholder: 'Nome do trabalho contém...' });
  const tree = h('div', { class: 'asec-hist-tree' });
  const gridBody = h('tbody');
  const detail = h('div', { class: 'asec-hist-detail' });
  const status = h('div', { class: 'asec-hist-status' });
  const table = h('div', { class: 'stable-wrap asec-hist-grid' }, h('table', { class: 'stable' },
    h('thead', null, h('tr', null, ['Data', 'Etapa', 'Servidor', 'Nome do Trabalho', 'Nome da Etapa', 'Mensagem', 'Duração', 'Tentativas'].map((t) => h('th', null, t)))), gridBody));

  const filter = () => ({ from: from.value, to: to.value, result: result.value, name: nameF.value });
  const showDetail = (x, run) => {
    clear(detail);
    if (!x) { detail.append(h('div', { class: 'asec-note' }, 'Selecione uma linha para ver os detalhes.')); return; }
    detail.append(
      h('div', { class: 'asec-sub-title' }, 'Detalhes da linha selecionada'),
      h('div', { class: 'asec-hist-kv' },
        ...[['Data', A.fmtDateTime(x.run_date, x.run_time)], ['Registro', num(x.instance_id)], ['Trabalho', run.jobName], ['Etapa', `${num(x.step_id)}${x.step_name ? ' - ' + x.step_name : ''}`],
          ['Resultado', A.runStatusText(x.run_status)], ['Duração', A.fmtDuration(x.run_duration)], ['Tentativas', num(x.retries_attempted)], ['Servidor', str(x.server) || '(local)']]
          .map(([k, v]) => h('div', null, h('b', null, k + ': '), String(v)))),
      h('pre', { class: 'asec-hist-msg' }, str(x.message)));
  };
  const draw = () => {
    clear(gridBody);
    const runs = filterRuns(st.runs, filter());
    for (const r of runs) {
      const o = r.outcome, key = `${r.jobId}:${num((o || r.steps[0]).instance_id)}`;
      const opened = st.open.has(key);
      const main = o || { step_id: 0, step_name: '(Resultado do trabalho)', run_status: 4, message: 'Execução sem resultado registrado.', run_date: r.steps[0].run_date, run_time: r.steps[0].run_time, run_duration: 0, retries_attempted: 0, server: '', instance_id: 0 };
      const rowOf = (x, child) => h('tr', { class: (st.sel === x ? 'sel ' : '') + (child ? 'asec-child' : ''), onclick: () => { st.sel = x; draw(); showDetail(x, r); } },
        h('td', null, child ? h('span', { class: 'asec-indent' }) : h('span', { class: 'asec-tw', onclick: (e) => { e.stopPropagation(); if (opened) st.open.delete(key); else st.open.add(key); draw(); } }, r.steps.length ? (opened ? '−' : '+') : ' '),
          statusIcon(num(x.run_status)), ' ', A.fmtDateTime(x.run_date, x.run_time)),
        h('td', { class: 'c' }, String(num(x.step_id))), h('td', null, str(x.server) || '(local)'), h('td', null, r.jobName), h('td', null, str(x.step_name)),
        h('td', { class: 'asec-msg', title: str(x.message) }, str(x.message)), h('td', null, A.fmtDuration(x.run_duration)), h('td', { class: 'c' }, String(num(x.retries_attempted))));
      gridBody.append(rowOf(main, false));
      if (opened) for (const x of r.steps) gridBody.append(rowOf(x, true));
    }
    if (!runs.length) gridBody.append(h('tr', null, h('td', { colSpan: 8, class: 'asec-empty' }, 'Nenhum registro de histórico para os critérios selecionados.')));
    status.textContent = `${runs.length} execução(ões)` + (runs.length !== st.runs.length ? ` (de ${st.runs.length})` : '');
  };
  const load = async () => {
    status.textContent = 'Carregando...';
    try {
      const where = st.job ? `WHERE h.job_id = (SELECT job_id FROM msdb.dbo.sysjobs WHERE name = ${qs(st.job)})` : '';
      const rows = await rowsOf(s, `SELECT h.instance_id, CAST(h.job_id AS nvarchar(36)) AS job_id, j.name AS job_name, h.step_id, h.step_name, h.message, h.run_status, h.run_date, h.run_time, h.run_duration, h.retries_attempted, h.server
        FROM msdb.dbo.sysjobhistory h LEFT JOIN msdb.dbo.sysjobs j ON j.job_id = h.job_id ${where} ORDER BY h.instance_id`, MSDB);
      st.runs = groupRuns(rows);
      st.jobs = (await rowsOf(s, 'SELECT name FROM msdb.dbo.sysjobs ORDER BY name', MSDB)).map((x) => x.name);
    } catch (e) { status.textContent = errText(e); st.runs = []; }
    drawTree(); draw(); showDetail(null);
  };
  const drawTree = () => {
    clear(tree);
    tree.append(h('div', { class: 'asec-tree-head' }, icon('log'), ' Histórico de trabalhos'));
    const node = (label, job) => h('div', { class: 'asec-tree-node' + (st.job === job ? ' sel' : ''), onclick: () => { st.job = job; load(); } }, icon('job'), h('span', null, label));
    tree.append(node('(Todos os trabalhos)', null), ...st.jobs.map((j) => node(j, j)));
  };
  const toolbar = h('div', { class: 'asec-hist-bar' },
    h('span', null, 'De:'), from, h('span', null, 'Até:'), to, result, nameF,
    h('button', { class: 'btn', type: 'button', onclick: load }, icon('refresh'), ' Atualizar'),
    h('button', { class: 'btn', type: 'button', onclick: () => {
      const runs = filterRuns(st.runs, filter());
      if (!runs.length) { toast('Não há registros para exportar.', 'info'); return; }
      downloadText(`historico-${(st.job || 'todos').replace(/[^\w.-]+/g, '_')}.csv`, historyCsv(runs), 'text/csv;charset=utf-8');
    } }, 'Exportar...'),
    h('button', { class: 'btn', type: 'button', onclick: async () => {
      const alvo = st.job ? `do trabalho '${st.job}'` : 'de TODOS os trabalhos';
      const r = await confirmBox(`Excluir o histórico ${alvo}? Esta ação não pode ser desfeita.`, 'Excluir Histórico', ['Sim', 'Não']);
      if (r !== 'Sim') return;
      try { await studio.exec(s, `EXEC msdb.dbo.sp_purge_jobhistory${st.job ? ` @job_name = ${qs(st.job)}` : ''}`, { db: MSDB }); } catch (e) { await showError(e); return; }
      toast('Histórico excluído.', 'ok');
      load();
    } }, icon('delete'), ' Excluir histórico'));
  for (const el of [from, to, result]) el.addEventListener('change', draw);
  nameF.addEventListener('input', draw);

  const right = h('div', { class: 'asec-hist-main' }, toolbar, table, status, detail);
  container.append(h('div', { class: 'asec-doc' }, splitter(tree, right, { vertical: true, ratio: 0.2, key: 'asec-hist' })));
  load();
}

// ---------------------------------------------------------------------------------------------
// Monitor de Atividade de Trabalho
// ---------------------------------------------------------------------------------------------
export async function jobActivityMonitor(s) {
  return studio.openDocument({
    id: `agent-activity:${s.id}`, title: `Monitor de Atividade de Trabalho - ${s.name}`, icon: 'activity',
    render: (container, doc) => buildActivity(container, s, doc),
    onClose: () => { stopTimer(s.id); },
  });
}
const timers = new Map();
const stopTimer = (id) => { clearInterval(timers.get(id)); timers.delete(id); };

function buildActivity(container, s, doc) {
  const st = { rows: [], sel: -1 };
  const body = h('tbody');
  const filterIn = input('', { placeholder: 'Filtrar por nome...' });
  const onlyRunning = h('input', { type: 'checkbox' });
  const auto = select([[0, 'Atualização automática: desligada'], [5, 'a cada 5 segundos'], [10, 'a cada 10 segundos'], [30, 'a cada 30 segundos'], [60, 'a cada 60 segundos']], 0);
  const status = h('div', { class: 'asec-hist-status' });
  const cols = ['Nome', 'Habilitado', 'Status', 'Resultado da Última Execução', 'Última Execução', 'Próxima Execução', 'Categoria', 'Executável', 'Agendado', 'ID da Categoria'];
  const table = h('div', { class: 'stable-wrap asec-hist-grid' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, cols.map((t) => h('th', null, t)))), body));
  const yn = (b) => (b ? 'Sim' : 'Não');

  const visible = () => {
    const f = filterIn.value.trim().toLowerCase();
    return st.rows.filter((r) => (!f || r.name.toLowerCase().includes(f)) && (!onlyRunning.checked || r.running));
  };
  const selected = () => visible()[st.sel];
  const draw = () => {
    clear(body);
    const list = visible();
    list.forEach((r, i) => {
      const tr = h('tr', { class: i === st.sel ? 'sel' : '', onclick: () => { st.sel = i; draw(); }, ondblclick: () => studio.invoke('./admin/agent.js', 'jobProperties', s, r.name),
        oncontextmenu: (e) => { st.sel = i; draw(); menu(e, r); } },
      h('td', null, icon(r.enabled ? 'job' : 'jobDisabled'), ' ', r.name), h('td', { class: 'c' }, yn(r.enabled)), h('td', null, r.status), h('td', null, r.lastOutcome), h('td', null, r.lastRun),
      h('td', null, r.nextRun), h('td', null, r.category), h('td', { class: 'c' }, yn(r.executable)), h('td', { class: 'c' }, yn(r.scheduled)), h('td', { class: 'c' }, String(r.categoryId)));
      body.append(tr);
    });
    if (!list.length) body.append(h('tr', null, h('td', { colSpan: 10, class: 'asec-empty' }, st.rows.length ? 'Nenhum trabalho corresponde ao filtro.' : 'Não há trabalhos neste servidor.')));
  };
  const load = async () => {
    try {
      const [jobs, cats] = await Promise.all([rowsOf(s, 'EXEC msdb.dbo.sp_help_job', MSDB), rowsOf(s, 'SELECT category_id, name FROM msdb.dbo.syscategories WHERE category_class = 1', MSDB).catch(() => [])]);
      const ids = new Map(cats.map((c) => [c.name, num(c.category_id)]));
      const keep = selected()?.name;
      st.rows = jobs.map((r) => activityRow(r, ids)).sort((a, b) => a.name.localeCompare(b.name));
      st.sel = Math.max(-1, visible().findIndex((r) => r.name === keep));
      status.textContent = `${st.rows.length} trabalho(s) - atualizado às ${new Date().toLocaleTimeString('pt-BR')}`;
    } catch (e) { status.textContent = errText(e); }
    draw();
  };
  const after = async () => { await load(); studio.emit('objects-changed', { server: s, folder: 'jobs' }); };
  const menu = (e, r) => contextMenu(e, [
    { text: 'Iniciar Trabalho na Etapa...', icon: 'execute', onClick: async () => { await studio.invoke('./admin/agent.js', 'startJob', s, r.name); await load(); } },
    { text: 'Parar Trabalho', icon: 'stop', onClick: async () => { await studio.invoke('./admin/agent.js', 'stopJob', s, r.name); await load(); } },
    '-',
    r.enabled ? { text: 'Desabilitar Trabalho', icon: 'jobDisabled', onClick: async () => { await studio.invoke('./admin/agent.js', 'enableJob', s, r.name, false); await load(); } }
      : { text: 'Habilitar Trabalho', icon: 'job', onClick: async () => { await studio.invoke('./admin/agent.js', 'enableJob', s, r.name, true); await load(); } },
    '-',
    { text: 'Exibir Histórico', icon: 'log', onClick: () => studio.invoke('./admin/agent.js', 'jobHistory', s, r.name) },
    { text: 'Atualizar', icon: 'refresh', onClick: load },
    { text: 'Propriedades', icon: 'properties', onClick: async () => { await studio.invoke('./admin/agent.js', 'jobProperties', s, r.name); } },
  ]);
  auto.onchange = () => {
    stopTimer(s.id);
    const sec = Number(auto.value);
    if (sec) timers.set(s.id, setInterval(() => { if (document.body.contains(container)) load(); else stopTimer(s.id); }, sec * 1000));
  };
  filterIn.addEventListener('input', () => { st.sel = -1; draw(); });
  onlyRunning.addEventListener('change', () => { st.sel = -1; draw(); });
  container.append(h('div', { class: 'asec-doc' },
    h('div', { class: 'asec-hist-bar' }, filterIn, h('label', { class: 'chk' }, onlyRunning, h('span', null, 'Somente em execução')), auto,
      h('button', { class: 'btn', type: 'button', onclick: load }, icon('refresh'), ' Atualizar'),
      h('button', { class: 'btn', type: 'button', onclick: (e) => { const r = selected(); if (r) menu({ clientX: e.clientX, clientY: e.clientY, preventDefault() {} }, r); } }, 'Ações ▾')),
    table, status));
  load();
}
