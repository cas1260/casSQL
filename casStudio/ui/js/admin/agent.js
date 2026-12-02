// SQL Server Agent (msdb): trabalhos, histórico, monitor, operadores, alertas, propriedades do Agent.
// T-SQL gerado em agent-sql.js (puro, testado em Node); diálogos de etapa/agenda em agent-dlg.js.
import { studio } from '../studio.js';
import { qn, qs } from '../sql.js';
import { confirmBox, showError, showDialog, toast, errText } from '../ui.js';
import { h, icon, clear, field, input, checkbox, select, simpleTable, rowsOf, num, str, adminDialog, selectDialog, checkList } from './security-ui.js';
import { planScript } from './security-sql.js';
import * as A from './agent-sql.js';
import { stepDialog, scheduleDialog } from './agent-dlg.js';
import { jobHistory, jobActivityMonitor } from './agent-mon.js';
import { operatorProperties, alertProperties, agentProperties, deleteOperator, deleteAlert } from './agent-ops.js';

export * from './agent-sql.js';
export { jobHistory, jobActivityMonitor, operatorProperties, alertProperties, agentProperties, deleteOperator, deleteAlert };

const MSDB = 'msdb';
export const guidOf = (v) => String(v || '').replace(/[{}]/g, '').trim().toUpperCase();
const todayInt = () => { const d = new Date(); return d.getFullYear() * 10000 + (d.getMonth() + 1) * 100 + d.getDate(); };
const jobBy = async (s, name) => {
  const [j] = await rowsOf(s, `SELECT CAST(job_id AS nvarchar(36)) AS job_id, name FROM msdb.dbo.sysjobs WHERE name = ${qs(name)}`);
  if (!j) throw new Error(`O trabalho '${name}' não existe.`);
  return { id: guidOf(j.job_id), name: j.name };
};

// ---------------------------------------------------------------------------------------------
// Carga de um trabalho
// ---------------------------------------------------------------------------------------------
let keySeq = 0;
async function loadJob(s, name) {
  const [j] = await rowsOf(s, `SELECT CAST(j.job_id AS nvarchar(36)) AS job_id, j.name, j.enabled, j.description, j.start_step_id, j.date_created, j.date_modified,
      j.notify_level_eventlog, j.notify_level_email, j.notify_level_page, j.notify_level_netsend, j.delete_level,
      c.name AS category, SUSER_SNAME(j.owner_sid) AS owner,
      eo.name AS email_op, po.name AS page_op, no.name AS netsend_op,
      (SELECT COUNT(*) FROM msdb.dbo.sysjobservers sv WHERE sv.job_id = j.job_id) AS has_target
    FROM msdb.dbo.sysjobs j LEFT JOIN msdb.dbo.syscategories c ON c.category_id = j.category_id
    LEFT JOIN msdb.dbo.sysoperators eo ON eo.id = j.notify_email_operator_id
    LEFT JOIN msdb.dbo.sysoperators po ON po.id = j.notify_page_operator_id
    LEFT JOIN msdb.dbo.sysoperators no ON no.id = j.notify_netsend_operator_id
    WHERE j.name = ${qs(name)}`);
  if (!j) throw new Error(`O trabalho '${name}' não existe.`);
  const id = guidOf(j.job_id);
  const [steps, scheds, last] = await Promise.all([
    rowsOf(s, `SELECT step_id, step_name, subsystem, command, database_name, database_user_name, on_success_action, on_success_step_id, on_fail_action, on_fail_step_id,
        retry_attempts, retry_interval, output_file_name, flags FROM msdb.dbo.sysjobsteps WHERE job_id = CAST(${qs(id)} AS uniqueidentifier) ORDER BY step_id`),
    rowsOf(s, `SELECT sc.schedule_id, sc.name, sc.enabled, sc.freq_type, sc.freq_interval, sc.freq_subday_type, sc.freq_subday_interval, sc.freq_relative_interval,
        sc.freq_recurrence_factor, sc.active_start_date, sc.active_end_date, sc.active_start_time, sc.active_end_time
      FROM msdb.dbo.sysjobschedules js JOIN msdb.dbo.sysschedules sc ON sc.schedule_id = js.schedule_id WHERE js.job_id = CAST(${qs(id)} AS uniqueidentifier) ORDER BY sc.schedule_id`),
    rowsOf(s, `SELECT TOP 1 run_date, run_time FROM msdb.dbo.sysjobhistory WHERE job_id = CAST(${qs(id)} AS uniqueidentifier) AND step_id = 0 ORDER BY instance_id DESC`).catch(() => []),
  ]);
  const keys = steps.map(() => `s${++keySeq}`);
  const byId = new Map(steps.map((x, i) => [num(x.step_id), keys[i]]));
  const out = {
    ...A.emptyJob(), id, name: j.name, owner: str(j.owner), category: str(j.category) || '[Uncategorized (Local)]', description: str(j.description), enabled: num(j.enabled) === 1,
    created: j.date_created, modified: j.date_modified, lastRun: last[0] ? A.fmtDateTime(last[0].run_date, last[0].run_time) : '',
    eventlog: num(j.notify_level_eventlog), deleteLevel: num(j.delete_level), local: num(j.has_target) > 0,
    email: { level: num(j.notify_level_email), op: str(j.email_op) }, page: { level: num(j.notify_level_page), op: str(j.page_op) }, netsend: { level: num(j.notify_level_netsend), op: str(j.netsend_op) },
    steps: steps.map((x, i) => {
      const fl = num(x.flags);
      return {
        _key: keys[i], name: x.step_name, db: str(x.database_name) || 'master', command: str(x.command), runAs: str(x.database_user_name), subsystem: str(x.subsystem),
        onSuccess: num(x.on_success_action), onSuccessKey: byId.get(num(x.on_success_step_id)) || '', onFail: num(x.on_fail_action), onFailKey: byId.get(num(x.on_fail_step_id)) || '',
        retries: num(x.retry_attempts), retryInterval: num(x.retry_interval), outputFile: str(x.output_file_name),
        appendFile: !!(fl & 2), includeInHistory: !!(fl & 4), logTable: !!(fl & 8), appendTable: !!(fl & 16),
      };
    }),
    schedules: scheds.map((x) => ({ key: `c${++keySeq}`, id: num(x.schedule_id), name: x.name, form: A.freqToSchedule(x, x.name, num(x.enabled) === 1), dirty: false })),
  };
  out.startKey = byId.get(num(j.start_step_id)) || out.steps[0]?._key || '';
  return out;
}

const cloneJob = (j) => JSON.parse(JSON.stringify(j));

// ---------------------------------------------------------------------------------------------
// Propriedades do trabalho
// ---------------------------------------------------------------------------------------------
export async function jobProperties(s, jobName = null) {
  const isNew = !jobName;
  let orig = A.emptyJob(), dbs = [], cats = [], ops = [], logins = [], alertsOf = [], allAlerts = [];
  try {
    if (!isNew) orig = await loadJob(s, jobName);
    const me = await rowsOf(s, 'SELECT CAST(SUSER_SNAME() AS nvarchar(128)) AS n');
    if (isNew) orig.owner = str(me[0]?.n) || 'sa';
    [dbs, cats, ops, logins, allAlerts] = await Promise.all([
      rowsOf(s, "SELECT name FROM sys.databases WHERE state_desc = 'ONLINE' ORDER BY name").then((r) => r.map((x) => x.name)),
      rowsOf(s, 'SELECT name FROM msdb.dbo.syscategories WHERE category_class = 1 ORDER BY name').then((r) => r.map((x) => x.name)),
      rowsOf(s, 'SELECT name FROM msdb.dbo.sysoperators ORDER BY name').then((r) => r.map((x) => x.name)),
      rowsOf(s, "SELECT name FROM sys.server_principals WHERE type IN ('S','U','G') ORDER BY name").then((r) => r.map((x) => x.name)),
      rowsOf(s, 'SELECT a.name, a.enabled, a.severity, a.message_id, j.name AS job FROM msdb.dbo.sysalerts a LEFT JOIN msdb.dbo.sysjobs j ON j.job_id = a.job_id ORDER BY a.name').catch(() => []),
    ]);
    alertsOf = isNew ? [] : allAlerts.filter((a) => a.job === orig.name);
  } catch (e) { return showError(e); }

  const cur = cloneJob(orig);
  const today = todayInt();
  const nameIn = input(orig.name, { style: 'width:100%' });
  const ownerIn = select(logins.includes(orig.owner) ? logins : [orig.owner, ...logins], orig.owner);
  const catSel = select(cats.includes(orig.category) ? cats : [orig.category, ...cats], orig.category);
  const descIn = h('textarea', { class: 'inp', rows: 5, spellcheck: false, value: orig.description });
  const enabled = checkbox('Habilitado', orig.enabled);

  const pages = [];
  // -- Geral
  pages.push({
    title: 'Geral', icon: 'job', render: (c) => c.append(h('div', { class: 'asec-form' },
      field('Nome:', nameIn), field('Proprietário:', ownerIn), field('Categoria:', catSel), field('Descrição:', descIn), enabled,
      isNew ? null : h('div', { class: 'asec-ro' },
        field('Origem:', h('span', null, '(local)')), field('Criado:', h('span', null, str(orig.created))),
        field('Última modificação:', h('span', null, str(orig.modified))), field('Última execução:', h('span', null, orig.lastRun || 'Nunca'))))),
  });
  // -- Etapas
  const stepsUi = { sel: -1 };
  pages.push({
    title: 'Etapas', icon: 'script', render: (c) => {
      const body = h('tbody');
      const startSel = select([], '');
      const draw = () => {
        clear(body);
        cur.steps.forEach((st, i) => {
          const tr = h('tr', { class: i === stepsUi.sel ? 'sel' : '', onclick: () => { stepsUi.sel = i; draw(); }, ondblclick: () => editStep(i) },
            h('td', { class: 'c' }, String(i + 1)), h('td', null, (cur.startKey === st._key ? '▶ ' : '') + st.name), h('td', null, 'Transact-SQL (T-SQL)'),
            h('td', null, A.actionText(st.onSuccess, st.onSuccessKey, cur.steps)), h('td', null, A.actionText(st.onFail, st.onFailKey, cur.steps)));
          body.append(tr);
        });
        if (!cur.steps.length) body.append(h('tr', null, h('td', { colSpan: 5, class: 'asec-empty' }, 'Este trabalho ainda não tem etapas.')));
        startSel.replaceChildren(...cur.steps.map((st, i) => h('option', { value: st._key, selected: st._key === cur.startKey }, `${i + 1}: ${st.name}`)));
        startSel.value = cur.startKey || cur.steps[0]?._key || '';
      };
      const editStep = async (i) => {
        const r = await stepDialog(s, { step: cur.steps[i], steps: cur.steps, dbs, isNew: false });
        if (r) { cur.steps[i] = r; draw(); }
      };
      const add = async (at) => {
        const base = { _key: `n${++keySeq}`, name: `Etapa ${cur.steps.length + 1}`, db: 'master', command: '', runAs: '', onSuccess: 3, onSuccessKey: '', onFail: 2, onFailKey: '', retries: 0, retryInterval: 0, outputFile: '', appendFile: false, logTable: false, appendTable: false, includeInHistory: false };
        const r = await stepDialog(s, { step: base, steps: cur.steps, dbs, isNew: true });
        if (!r) return;
        cur.steps = A.insertStep(cur.steps, at, r);
        if (!cur.startKey) cur.startKey = r._key;
        stepsUi.sel = at; draw();
      };
      startSel.onchange = () => { cur.startKey = startSel.value; draw(); };
      c.append(h('div', { class: 'asec-form' },
        h('div', { class: 'asec-note' }, 'Lista de etapas do trabalho:'),
        h('div', { class: 'stable-wrap asec-steps' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, ['Etapa', 'Nome', 'Tipo', 'Em Caso de Êxito', 'Em Caso de Falha'].map((t) => h('th', null, t)))), body)),
        field('Etapa inicial:', startSel),
        h('div', { class: 'asec-btnrow' },
          h('button', { class: 'btn', type: 'button', onclick: () => add(cur.steps.length) }, 'Novo...'),
          h('button', { class: 'btn', type: 'button', onclick: () => add(stepsUi.sel >= 0 ? stepsUi.sel : cur.steps.length) }, 'Inserir...'),
          h('button', { class: 'btn', type: 'button', onclick: () => stepsUi.sel >= 0 && editStep(stepsUi.sel) }, 'Editar...'),
          h('button', { class: 'btn', type: 'button', onclick: () => {
            if (stepsUi.sel < 0) return;
            const gone = cur.steps[stepsUi.sel]._key;
            cur.steps = A.removeStep(cur.steps, stepsUi.sel);
            if (cur.startKey === gone) cur.startKey = cur.steps[0]?._key || '';
            stepsUi.sel = Math.min(stepsUi.sel, cur.steps.length - 1); draw();
          } }, 'Excluir'),
          h('button', { class: 'btn', type: 'button', title: 'Mover para cima', onclick: () => { if (stepsUi.sel > 0) { cur.steps = A.moveStep(cur.steps, stepsUi.sel, -1); stepsUi.sel--; draw(); } } }, icon('up')),
          h('button', { class: 'btn', type: 'button', title: 'Mover para baixo', onclick: () => { if (stepsUi.sel >= 0 && stepsUi.sel < cur.steps.length - 1) { cur.steps = A.moveStep(cur.steps, stepsUi.sel, 1); stepsUi.sel++; draw(); } } }, icon('down')))));
      draw();
    },
  });
  // -- Agendas
  const allSchedules = async () => (await rowsOf(s, 'SELECT schedule_id, name FROM msdb.dbo.sysschedules ORDER BY name')).map((x) => ({ id: num(x.schedule_id), name: x.name }));
  pages.push({
    title: 'Agendas', icon: 'job', render: (c) => {
      const sel = { i: -1 };
      const body = h('tbody');
      const draw = () => {
        clear(body);
        cur.schedules.forEach((sc, i) => body.append(h('tr', { class: i === sel.i ? 'sel' : '', onclick: () => { sel.i = i; draw(); }, ondblclick: () => edit(i) },
          h('td', { class: 'c' }, String(i + 1)), h('td', null, sc.form.name), h('td', { class: 'c' }, sc.form.enabled ? 'Sim' : 'Não'), h('td', null, A.scheduleSummary(sc.form)))));
        if (!cur.schedules.length) body.append(h('tr', null, h('td', { colSpan: 4, class: 'asec-empty' }, 'Este trabalho não tem agendas.')));
      };
      const names = (except = -1) => cur.schedules.filter((_, i) => i !== except).map((x) => x.form.name);
      const edit = async (i) => {
        const r = await scheduleDialog({ form: cur.schedules[i].form, names: names(i), isNew: false, today });
        if (r) { cur.schedules[i].form = r; cur.schedules[i].dirty = true; draw(); }
      };
      c.append(h('div', { class: 'asec-form' },
        h('div', { class: 'asec-note' }, 'Lista de agendas:'),
        h('div', { class: 'stable-wrap asec-steps' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, ['Nº', 'Nome', 'Habilitada', 'Descrição'].map((t) => h('th', null, t)))), body)),
        h('div', { class: 'asec-btnrow' },
          h('button', { class: 'btn', type: 'button', onclick: async () => {
            const r = await scheduleDialog({ form: A.defaultSchedule(today), names: [...names(), ...(await allSchedules()).map((x) => x.name)], isNew: true, today });
            if (r) { cur.schedules.push({ key: `c${++keySeq}`, id: 0, name: r.name, form: r, dirty: true }); sel.i = cur.schedules.length - 1; draw(); }
          } }, 'Nova...'),
          h('button', { class: 'btn', type: 'button', onclick: async () => {
            const used = new Set(cur.schedules.map((x) => x.id));
            const all = (await allSchedules()).filter((x) => !used.has(x.id));
            if (!all.length) { toast('Não há outras agendas para selecionar.', 'info'); return; }
            const r = await selectDialog({ title: 'Selecionar Agenda', load: async () => all.map((x) => ({ name: x.name, icon: 'job' })), multi: false });
            if (!r) return;
            const hit = all.find((x) => x.name === r[0]);
            const [row] = await rowsOf(s, `SELECT * FROM msdb.dbo.sysschedules WHERE schedule_id = ${hit.id}`);
            cur.schedules.push({ key: `c${++keySeq}`, id: hit.id, name: hit.name, form: A.freqToSchedule(row, hit.name, num(row.enabled) === 1), dirty: false });
            sel.i = cur.schedules.length - 1; draw();
          } }, 'Selecionar existente...'),
          h('button', { class: 'btn', type: 'button', onclick: () => sel.i >= 0 && edit(sel.i) }, 'Editar...'),
          h('button', { class: 'btn', type: 'button', onclick: () => { if (sel.i >= 0) { cur.schedules.splice(sel.i, 1); sel.i = -1; draw(); } } }, 'Remover'))));
      draw();
    },
  });
  // -- Alertas
  pages.push({
    title: 'Alertas', icon: 'alert', render: (c) => {
      const body = h('tbody');
      for (const a of alertsOf) body.append(h('tr', null, h('td', null, a.name), h('td', { class: 'c' }, num(a.enabled) ? 'Sim' : 'Não'), h('td', null, num(a.severity) ? `Gravidade ${a.severity}` : `Erro ${a.message_id}`)));
      if (!alertsOf.length) body.append(h('tr', null, h('td', { colSpan: 3, class: 'asec-empty' }, 'Nenhum alerta executa este trabalho.')));
      c.append(h('div', { class: 'asec-form' }, h('div', { class: 'asec-note' }, 'Alertas que executam este trabalho:'),
        h('div', { class: 'stable-wrap asec-steps' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, ['Nome', 'Habilitado', 'Tipo'].map((t) => h('th', null, t)))), body)),
        h('div', { class: 'asec-btnrow' }, h('button', { class: 'btn', type: 'button', disabled: isNew, title: isNew ? 'Salve o trabalho antes de criar alertas para ele.' : '', onclick: () => studio.invoke('./admin/agent.js', 'alertProperties', s, null) }, 'Adicionar...'))));
    },
  });
  // -- Notificações
  const notif = {};
  pages.push({
    title: 'Notificações', icon: 'operator', render: (c) => {
      const row = (key, label, disabled) => {
        const on = h('input', { type: 'checkbox', checked: cur[key].level > 0, disabled });
        const op = select(['', ...ops], cur[key].op, { disabled: disabled || !cur[key].level });
        const when = select(A.NOTIFY_LEVELS.filter(([k]) => k), cur[key].level || 2, { disabled: disabled || !cur[key].level });
        const sync = () => { op.disabled = when.disabled = !on.checked; cur[key] = { level: on.checked ? Number(when.value) : 0, op: on.checked ? op.value : '' }; };
        on.onchange = op.onchange = when.onchange = sync;
        return h('div', { class: 'asec-notify' }, h('label', { class: 'chk' }, on, h('span', null, label)), op, when);
      };
      const evl = select([[0, 'Nunca'], [1, 'Quando o trabalho for bem-sucedido'], [2, 'Quando o trabalho falhar'], [3, 'Quando o trabalho for concluído']], cur.eventlog);
      evl.onchange = () => { cur.eventlog = Number(evl.value); };
      const del = select([[0, 'Nunca'], [1, 'Quando o trabalho for bem-sucedido'], [2, 'Quando o trabalho falhar'], [3, 'Quando o trabalho for concluído']], cur.deleteLevel);
      del.onchange = () => { cur.deleteLevel = Number(del.value); };
      c.append(h('div', { class: 'asec-form' },
        row('email', 'Email', false), row('page', 'Pager', false), row('netsend', 'Net send (indisponível no casSQL)', true),
        field('Gravar no log de eventos do aplicativo do Windows:', evl), field('Excluir o trabalho automaticamente:', del),
        h('div', { class: 'asec-note' }, 'O casSQL não envia e-mail nem pager: as notificações ficam registradas no trabalho, mas nada é entregue.')));
    },
  });
  // -- Destinos
  const targetCb = checkbox('Servidor local (destino do trabalho)', cur.local);
  targetCb.input.onchange = () => { cur.local = targetCb.checked; };
  pages.push({ title: 'Destinos', icon: 'server', render: (c) => c.append(h('div', { class: 'asec-form' }, h('div', { class: 'asec-note' }, 'Servidor de destino do trabalho:'), targetCb)) });

  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i);
    dlg.showPage(back);
    cur.name = nameIn.value.trim(); cur.owner = ownerIn.value; cur.category = catSel.value; cur.description = descIn.value; cur.enabled = enabled.checked;
    if (!cur.name) { dlg.showPage(0); throw new Error('O nome do trabalho é obrigatório.'); }
    if (isNew && !cur.steps.length) {
      const r = await confirmBox('Este trabalho não tem etapas e não poderá ser executado. Salvar assim mesmo?', 'cas Management Studio', ['Sim', 'Não']);
      if (r !== 'Sim') throw new Error('Adicione ao menos uma etapa na página Etapas.');
    }
    const batches = A.jobPlanBatches(orig.id || null, isNew ? null : orig, cur);
    const plan = batches.map((b) => ({ db: MSDB, sql: b }));
    return { plan, folders: [{ folder: 'jobs' }] };
  };
  const dlg = adminDialog({ s, db: MSDB, title: isNew ? 'Novo Trabalho' : `Propriedades do Trabalho - ${orig.name}`, icon: 'job', width: 860, height: 620, pages, collect });
  return dlg;
}

// ---------------------------------------------------------------------------------------------
// Ações sobre trabalhos
// ---------------------------------------------------------------------------------------------
export async function startJob(s, job, stepName) {
  let steps = [];
  try { steps = await rowsOf(s, `SELECT step_id, step_name FROM msdb.dbo.sysjobsteps WHERE job_id = (SELECT job_id FROM msdb.dbo.sysjobs WHERE name = ${qs(job)}) ORDER BY step_id`); } catch (e) { return showError(e); }
  if (!steps.length) return showError(new Error(`O trabalho '${job}' não tem etapas.`));
  let chosen = stepName || null;
  if (!chosen && steps.length > 1) {
    const sel = select(steps.map((x) => [x.step_name, `${x.step_id}: ${x.step_name}`]), steps[0].step_name);
    const r = await showDialog({
      title: `Iniciar Trabalho em ${job}`, icon: 'job', width: 480, resizable: false,
      content: h('div', { class: 'asec-form' }, h('div', { class: 'asec-note' }, 'Este trabalho tem várias etapas. Escolha a etapa em que ele deve iniciar:'), field('Iniciar na etapa:', sel)),
      buttons: [{ text: 'Iniciar', primary: true, onClick: () => sel.value }, { text: 'Cancelar', cancel: true }],
    }).result;
    if (!r) return false;
    chosen = r;
  }
  const status = h('div', { class: 'asec-note' }, 'Iniciando o trabalho...');
  const dlg = showDialog({ title: `Iniciar Trabalho em ${job}`, icon: 'job', width: 560, height: 260, content: h('div', { class: 'asec-form' }, status), buttons: [{ text: 'Fechar', primary: true }] });
  try {
    const before = num((await rowsOf(s, 'SELECT ISNULL(MAX(instance_id), 0) AS m FROM msdb.dbo.sysjobhistory', MSDB).catch(() => [{ m: 0 }]))[0]?.m);
    const r = await studio.exec(s, `EXEC msdb.dbo.sp_start_job @job_name = ${qs(job)}${chosen ? `, @step_name = ${qs(chosen)}` : ''}`, { db: MSDB });
    const msgs = (r.messages || []).filter((m) => m.kind === 'info').map((m) => m.text).join('\n');
    const hist = await rowsOf(s, `SELECT instance_id, step_id, step_name, run_status, message, run_date, run_time FROM msdb.dbo.sysjobhistory WHERE instance_id > ${before} AND job_id = (SELECT job_id FROM msdb.dbo.sysjobs WHERE name = ${qs(job)}) ORDER BY instance_id`, MSDB).catch(() => []);
    const h0 = hist.find((x) => num(x.step_id) === 0);
    const first = hist.find((x) => num(x.step_id) > 0);
    const ok = !h0 || num(h0.run_status) === 1;
    status.className = 'asec-note ' + (ok ? 'ok' : 'err');
    let text = `${msgs || 'Trabalho iniciado.'}\n\n` + (h0 ? `Resultado: ${A.runStatusText(h0.run_status)} (${A.fmtDateTime(h0.run_date, h0.run_time)})\n${str(h0.message)}` : 'Não há histórico novo para este trabalho.');
    if (chosen && first && first.step_name !== chosen) {
      text += `\n\nAviso: a etapa inicial pedida era '${chosen}', mas o casSQL ignora @step_name e executou o trabalho desde a primeira etapa ('${first.step_name}').`;
      status.className = 'asec-note err';
    }
    status.textContent = text;
  } catch (e) { status.className = 'asec-note err'; status.textContent = errText(e); }
  studio.emit('objects-changed', { server: s, folder: 'jobs' });
  return dlg.result;
}

export async function stopJob(s, job) {
  try {
    await studio.exec(s, `EXEC msdb.dbo.sp_stop_job @job_name = ${qs(job)}`, { db: MSDB });
    toast(`Parada solicitada para '${job}'. O casSQL executa trabalhos de forma síncrona: um trabalho já em andamento não pode ser interrompido.`, 'info', 6000);
  } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'jobs' });
  return true;
}

export async function enableJob(s, job, on) {
  try { await studio.exec(s, `EXEC msdb.dbo.sp_update_job @job_name = ${qs(job)}, @enabled = ${on ? 1 : 0}`, { db: MSDB }); } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'jobs' });
  toast(`Trabalho '${job}' ${on ? 'habilitado' : 'desabilitado'}.`, 'ok');
  return true;
}

export async function deleteJob(s, job) {
  const r = await confirmBox(`Excluir o trabalho '${job}'?\n\nO histórico do trabalho também será excluído.`, 'Excluir Objeto', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  try { await studio.exec(s, `EXEC msdb.dbo.sp_delete_job @job_name = ${qs(job)}, @delete_history = 1, @delete_unused_schedule = 1`, { db: MSDB }); } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'jobs' });
  toast(`Trabalho '${job}' excluído.`, 'ok');
  return true;
}
