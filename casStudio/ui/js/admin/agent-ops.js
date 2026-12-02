// Operador, Alerta e Propriedades do SQL Server Agent.
import { studio } from '../studio.js';
import { qs } from '../sql.js';
import { confirmBox, showError, showDialog, toast, errText } from '../ui.js';
import { h, clear, field, input, checkbox, select, rowsOf, num, str, adminDialog } from './security-ui.js';
import * as A from './agent-sql.js';

const MSDB = 'msdb';
const timeIn = (v) => h('input', { class: 'inp', type: 'time', step: 1, value: A.intToTime(v), style: 'width:110px' });

// ---------------------------------------------------------------------------------------------
// Operador
// ---------------------------------------------------------------------------------------------
export async function operatorProperties(s, name = null) {
  const isNew = !name;
  let orig = { name: '', enabled: true, email: '', pager: '', pagerDays: 0, wdStart: 80000, wdEnd: 180000, saStart: 80000, saEnd: 180000, suStart: 80000, suEnd: 180000, jobs: [], alerts: [] };
  try {
    if (!isNew) {
      const [o] = await rowsOf(s, `SELECT id, name, enabled, email_address, pager_address, pager_days, weekday_pager_start_time, weekday_pager_end_time,
        saturday_pager_start_time, saturday_pager_end_time, sunday_pager_start_time, sunday_pager_end_time FROM msdb.dbo.sysoperators WHERE name = ${qs(name)}`, MSDB);
      if (!o) throw new Error(`O operador '${name}' não existe.`);
      const id = num(o.id);
      const [jobs, alerts] = await Promise.all([
        rowsOf(s, `SELECT name FROM msdb.dbo.sysjobs WHERE notify_email_operator_id = ${id} OR notify_page_operator_id = ${id} OR notify_netsend_operator_id = ${id} ORDER BY name`, MSDB).catch(() => []),
        rowsOf(s, `SELECT a.name FROM msdb.dbo.sysnotifications n JOIN msdb.dbo.sysalerts a ON a.id = n.alert_id WHERE n.operator_id = ${id} ORDER BY a.name`, MSDB).catch(() => []),
      ]);
      orig = {
        name: o.name, enabled: num(o.enabled) === 1, email: str(o.email_address), pager: str(o.pager_address), pagerDays: num(o.pager_days),
        wdStart: num(o.weekday_pager_start_time), wdEnd: num(o.weekday_pager_end_time), saStart: num(o.saturday_pager_start_time), saEnd: num(o.saturday_pager_end_time),
        suStart: num(o.sunday_pager_start_time), suEnd: num(o.sunday_pager_end_time), jobs: jobs.map((x) => x.name), alerts: alerts.map((x) => x.name),
      };
    }
  } catch (e) { return showError(e); }

  const nameIn = input(orig.name, { style: 'width:100%' });
  const enabled = checkbox('Habilitado', orig.enabled);
  const email = input(orig.email), pager = input(orig.pager);
  const days = A.DAYS.map(([b, n], i) => checkbox(n, !!(orig.pagerDays & b)));
  const wd = [timeIn(orig.wdStart), timeIn(orig.wdEnd)], sa = [timeIn(orig.saStart), timeIn(orig.saEnd)], su = [timeIn(orig.suStart), timeIn(orig.suEnd)];
  const dayRow = (label, [a, b]) => h('div', { class: 'asec-inline' }, h('span', { style: 'width:140px' }, label), a, h('span', null, 'até'), b);
  const list = (items, empty) => h('div', { class: 'asec-members' }, items.length ? items.map((n) => h('div', { class: 'asec-member' }, n)) : h('div', { class: 'asec-empty' }, empty));

  const pages = [
    {
      title: 'Geral', icon: 'operator', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Nome:', nameIn), enabled,
        h('fieldset', { class: 'group' }, h('legend', null, 'Informações de notificação'),
          field('Nome do e-mail:', email), field('Endereço do pager:', pager),
          h('div', { class: 'asec-note' }, 'Net send não está disponível.')),
        h('fieldset', { class: 'group' }, h('legend', null, 'Agenda de plantão do pager'),
          h('div', { class: 'asec-days' }, days),
          dayRow('Dias úteis: das', wd), dayRow('Sábado: das', sa), dayRow('Domingo: das', su)))),
    },
    {
      title: 'Notificações', icon: 'alert', render: (c) => c.append(h('div', { class: 'asec-form' },
        h('div', { class: 'asec-sub-title' }, 'Alertas que notificam este operador:'), list(orig.alerts, 'Nenhum alerta.'),
        h('div', { class: 'asec-sub-title' }, 'Trabalhos que notificam este operador:'), list(orig.jobs, 'Nenhum trabalho.'))),
    },
  ];
  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    dlg.showPage(0); dlg.showPage(1); dlg.showPage(back);
    const t = (el) => A.timeToInt(el.value);
    const cur = {
      name: nameIn.value.trim(), enabled: enabled.checked, email: email.value.trim(), pager: pager.value.trim(), pagerDays: A.pagerDayMask(days.map((d) => d.checked)),
      wdStart: t(wd[0]), wdEnd: t(wd[1]), saStart: t(sa[0]), saEnd: t(sa[1]), suStart: t(su[0]), suEnd: t(su[1]),
    };
    if (!cur.name) { dlg.showPage(0); throw new Error('O nome do operador é obrigatório.'); }
    const plan = [{ db: MSDB, sql: isNew ? A.addOperatorSql(cur) : A.updateOperatorSql(orig.name, cur) }];
    return { plan, folders: [{ folder: 'operators' }] };
  };
  return adminDialog({ s, db: MSDB, title: isNew ? 'Novo Operador' : `Propriedades do Operador - ${orig.name}`, icon: 'operator', width: 640, height: 540, pages, collect });
}

export async function deleteOperator(s, name) {
  const r = await confirmBox(`Excluir o operador '${name}'?`, 'Excluir Objeto', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  try { await studio.exec(s, `EXEC msdb.dbo.sp_delete_operator @name = ${qs(name)}`, { db: MSDB }); } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'operators' });
  return true;
}

// ---------------------------------------------------------------------------------------------
// Alerta
// ---------------------------------------------------------------------------------------------
export async function alertProperties(s, name = null) {
  const isNew = !name;
  let orig = { name: '', enabled: true, kind: 'severity', severity: 17, messageId: 0, db: '', keyword: '', delay: 0, includeEmail: false, includePager: false, extra: '', jobName: '', notifs: [], last: '', count: 0, perf: '' };
  let dbs = [], jobs = [], ops = [];
  try {
    [dbs, jobs, ops] = await Promise.all([
      rowsOf(s, "SELECT name FROM sys.databases WHERE state_desc = 'ONLINE' ORDER BY name").then((r) => r.map((x) => x.name)),
      rowsOf(s, 'SELECT name FROM msdb.dbo.sysjobs ORDER BY name', MSDB).then((r) => r.map((x) => x.name)),
      rowsOf(s, 'SELECT name FROM msdb.dbo.sysoperators ORDER BY name', MSDB).then((r) => r.map((x) => x.name)),
    ]);
    if (!isNew) {
      const [a] = await rowsOf(s, `SELECT a.id, a.name, a.enabled, a.severity, a.message_id, a.database_name, a.event_description_keyword, a.delay_between_responses,
        a.include_event_description, a.notification_message, a.occurrence_count, a.last_occurrence_date, a.last_occurrence_time, a.performance_condition, j.name AS job_name
        FROM msdb.dbo.sysalerts a LEFT JOIN msdb.dbo.sysjobs j ON j.job_id = a.job_id WHERE a.name = ${qs(name)}`, MSDB);
      if (!a) throw new Error(`O alerta '${name}' não existe.`);
      const n = await rowsOf(s, `SELECT o.name AS op, n.notification_method AS method FROM msdb.dbo.sysnotifications n JOIN msdb.dbo.sysoperators o ON o.id = n.operator_id WHERE n.alert_id = ${num(a.id)}`, MSDB).catch(() => []);
      const inc = num(a.include_event_description);
      orig = {
        name: a.name, enabled: num(a.enabled) === 1, kind: num(a.message_id) ? 'message' : 'severity', severity: num(a.severity), messageId: num(a.message_id), db: str(a.database_name),
        keyword: str(a.event_description_keyword), delay: num(a.delay_between_responses), includeEmail: !!(inc & 1), includePager: !!(inc & 2), extra: str(a.notification_message),
        jobName: str(a.job_name), notifs: n.map((x) => ({ op: x.op, method: num(x.method) })), last: num(a.last_occurrence_date) ? A.fmtDateTime(a.last_occurrence_date, a.last_occurrence_time) : 'Nunca',
        count: num(a.occurrence_count), perf: str(a.performance_condition),
      };
    }
  } catch (e) { return showError(e); }

  const nameIn = input(orig.name, { style: 'width:100%' });
  const enabled = checkbox('Habilitado', orig.enabled);
  const typeSel = select([['event', 'Alerta de evento do SQL Server']], 'event');
  const dbSel = select([['', '<todos os bancos de dados>'], ...dbs.map((d) => [d, d])], orig.db);
  const kSev = h('input', { type: 'radio', name: 'asec-ak', checked: orig.kind === 'severity' });
  const kMsg = h('input', { type: 'radio', name: 'asec-ak', checked: orig.kind === 'message' });
  const sevSel = select(Array.from({ length: 25 }, (_, i) => [i + 1, `${String(i + 1).padStart(3, '0')} - ${i + 1 <= 10 ? 'Informação' : i + 1 <= 16 ? 'Erro do usuário' : 'Erro de recurso/sistema'}`]), orig.severity || 17);
  const msgIn = h('input', { class: 'inp num', type: 'number', min: 0, value: orig.messageId || '', style: 'width:120px' });
  const kw = input(orig.keyword, { style: 'width:100%' });
  const syncKind = () => { sevSel.disabled = !kSev.checked; msgIn.disabled = !kMsg.checked; };
  kSev.onchange = kMsg.onchange = syncKind; syncKind();
  const jobSel = select([['', '(Nenhum)'], ...jobs.map((j) => [j, j])], orig.jobName);
  const notifs = new Map(orig.notifs.map((n) => [n.op, n.method]));
  const opBody = h('tbody');
  for (const op of ops) {
    const m = notifs.get(op) || 0;
    const mk = (bit, dis) => h('input', { type: 'checkbox', checked: !!(m & bit), disabled: dis, onchange: (e) => { const v = (notifs.get(op) || 0); notifs.set(op, e.target.checked ? v | bit : v & ~bit); } });
    opBody.append(h('tr', null, h('td', null, op), h('td', { class: 'c' }, mk(1)), h('td', { class: 'c' }, mk(2)), h('td', { class: 'c' }, mk(4, true))));
  }
  if (!ops.length) opBody.append(h('tr', null, h('td', { colSpan: 4, class: 'asec-empty' }, 'Não há operadores. Crie um operador para notificá-lo.')));
  const inclEmail = checkbox('Email', orig.includeEmail), inclPager = checkbox('Pager', orig.includePager);
  const extra = h('textarea', { class: 'inp', rows: 4, spellcheck: false, value: orig.extra });
  const delay = h('input', { class: 'inp num', type: 'number', min: 0, value: orig.delay, style: 'width:90px' });

  const pages = [
    {
      title: 'Geral', icon: 'alert', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Nome:', nameIn), enabled, field('Tipo:', typeSel),
        h('fieldset', { class: 'group' }, h('legend', null, 'Definição do alerta de evento'),
          field('Nome do banco de dados:', dbSel),
          h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, kSev, h('span', null, 'Gravidade:')), sevSel),
          h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, kMsg, h('span', null, 'Número do erro:')), msgIn),
          field('O texto da mensagem de erro contém:', kw)),
        orig.perf ? h('div', { class: 'asec-note' }, `Condição de desempenho: ${orig.perf}`) : null)),
    },
    {
      title: 'Resposta', icon: 'job', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Executar trabalho:', jobSel),
        h('div', { class: 'asec-sub-title' }, 'Notificar operadores:'),
        h('div', { class: 'stable-wrap asec-steps' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, ['Operador', 'E-mail', 'Pager', 'Net send'].map((t) => h('th', null, t)))), opBody)),
        h('div', { class: 'asec-note' }, 'O casSQL registra as notificações, mas não envia e-mail nem pager.'))),
    },
    {
      title: 'Opções', icon: 'properties', render: (c) => c.append(h('div', { class: 'asec-form' },
        h('div', { class: 'asec-sub-title' }, 'Incluir o texto do erro do alerta em:'), h('div', { class: 'asec-inline' }, inclEmail, inclPager),
        field('Mensagem de notificação adicional a enviar:', extra), field('Atraso entre as respostas (segundos):', delay))),
    },
  ];
  if (!isNew) pages.push({
    title: 'Histórico', icon: 'log', render: (c) => c.append(h('div', { class: 'asec-form asec-ro' },
      field('Data da última ocorrência do alerta:', h('span', null, orig.last)), field('Número de ocorrências:', h('span', null, String(orig.count))))),
  });
  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i);
    dlg.showPage(back);
    const cur = {
      name: nameIn.value.trim(), enabled: enabled.checked, kind: kMsg.checked ? 'message' : 'severity', severity: Number(sevSel.value), messageId: Number(msgIn.value) || 0,
      db: dbSel.value, keyword: kw.value.trim(), delay: Number(delay.value) || 0, includeEmail: inclEmail.checked, includePager: inclPager.checked, extra: extra.value.trim(), jobName: jobSel.value,
    };
    if (!cur.name) { dlg.showPage(0); throw new Error('O nome do alerta é obrigatório.'); }
    if (cur.kind === 'message' && !cur.messageId) { dlg.showPage(0); throw new Error('Informe o número do erro.'); }
    const plan = [{ db: MSDB, sql: isNew ? A.addAlertSql(cur) : A.updateAlertSql(orig.name, cur) }];
    const now = [...notifs].map(([op, method]) => ({ op, method }));
    for (const q of A.notificationsDiff(cur.name, orig.notifs, now)) plan.push({ db: MSDB, sql: q });
    return { plan, folders: [{ folder: 'alerts' }] };
  };
  return adminDialog({ s, db: MSDB, title: isNew ? 'Novo Alerta' : `Propriedades do Alerta - ${orig.name}`, icon: 'alert', width: 700, height: 560, pages, collect });
}

export async function deleteAlert(s, name) {
  const r = await confirmBox(`Excluir o alerta '${name}'?`, 'Excluir Objeto', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  try { await studio.exec(s, `EXEC msdb.dbo.sp_delete_alert @name = ${qs(name)}`, { db: MSDB }); } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'alerts' });
  return true;
}

// ---------------------------------------------------------------------------------------------
// Propriedades do SQL Server Agent (somente leitura + limpeza de histórico)
// ---------------------------------------------------------------------------------------------
const YES = (v) => (num(v) ? 'Sim' : 'Não');
export async function agentProperties(s) {
  let p;
  try {
    const r = await rowsOf(s, 'EXEC msdb.dbo.sp_get_sqlagent_properties', MSDB);
    p = r[0];
    if (!p) throw new Error('O servidor não devolveu as propriedades do SQL Server Agent.');
  } catch (e) { return showError(e); }
  const kv = (rows) => h('div', { class: 'asec-form asec-ro' }, rows.map(([k, v]) => field(k, h('span', null, v === '' || v == null ? '—' : String(v)))));
  const oldest = h('input', { class: 'inp', type: 'date' });
  const pages = [
    { title: 'Geral', icon: 'agent', render: (c) => c.append(kv([['Reiniciar automaticamente o SQL Server se ele parar de responder inesperadamente', YES(p.sqlserver_restart)], ['Reiniciar automaticamente o SQL Server Agent', YES(p.auto_start)],
      ['Arquivo de log de erros', str(p.errorlog_file)], ['Conta de serviço', str(p.startup_account)], ['Nível de log de erros', str(p.errorlogging_level)]])) },
    { title: 'Avançado', icon: 'properties', render: (c) => c.append(kv([['Encaminhar eventos para outro servidor', p.msx_server_name ? 'Sim' : 'Não'], ['Servidor (MSX)', str(p.msx_server_name)], ['Tempo limite de desligamento de trabalhos (s)', str(p.job_shutdown_timeout)],
      ['Percentual de CPU ocioso', str(p.idle_cpu_percent)], ['Duração de CPU ociosa (s)', str(p.idle_cpu_duration)]])) },
    { title: 'Sistema de Alerta', icon: 'alert', render: (c) => c.append(kv([['Perfil de e-mail', str(p.email_profile)], ['Salvar na pasta de itens enviados', YES(p.email_save_in_sent_folder)], ['Substituir tokens de alerta', YES(p.replace_alert_tokens_enabled)]])) },
    { title: 'Conexão', icon: 'server', render: (c) => c.append(kv([['Alias do servidor local', str(p.local_host_server)], ['Tempo limite de logon (s)', str(p.login_timeout)], ['Usar autenticação do SQL Server', YES(p.regular_connections)], ['Logon', str(p.host_login_name)]])) },
    {
      title: 'Histórico', icon: 'log', render: (c) => c.append(h('div', { class: 'asec-form' },
        kv([['Tamanho máximo das linhas do log de histórico', str(p.jobhistory_max_rows)], ['Máximo de linhas de histórico por trabalho', str(p.jobhistory_max_rows_per_job)]]),
        h('div', { class: 'asec-note' }, 'O casSQL não permite alterar os limites; o histórico pode ser limpo manualmente.'),
        h('fieldset', { class: 'group' }, h('legend', null, 'Remover histórico do agente'),
          h('div', { class: 'asec-inline' }, h('span', null, 'Remover registros anteriores a:'), oldest,
            h('button', { class: 'btn', type: 'button', onclick: async () => {
              if (!oldest.value) { toast('Escolha uma data.', 'info'); return; }
              const r = await confirmBox(`Remover o histórico de todos os trabalhos anterior a ${A.fmtRunDate(A.dateToInt(oldest.value))}?`, 'Remover Histórico', ['Sim', 'Não']);
              if (r !== 'Sim') return;
              try { await studio.exec(s, `EXEC msdb.dbo.sp_purge_jobhistory @oldest_date = ${qs(oldest.value + 'T00:00:00')}`, { db: MSDB }); toast('Histórico removido.', 'ok'); } catch (e) { await showError(e); }
            } }, 'Remover agora'))))),
    },
  ];
  return showDialog({ title: `Propriedades do SQL Server Agent - ${s.name}`, icon: 'agent', width: 760, height: 520, pages, buttons: [{ text: 'Fechar', primary: true }] }).result;
}
