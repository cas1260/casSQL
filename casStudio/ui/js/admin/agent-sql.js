// Geração pura de T-SQL e formatação do SQL Server Agent (sem DOM: testável em Node).
import { qn, qs } from '../sql.js';

const p2 = (n) => String(n).padStart(2, '0');
export const DAYS = [[1, 'domingo'], [2, 'segunda-feira'], [4, 'terça-feira'], [8, 'quarta-feira'], [16, 'quinta-feira'], [32, 'sexta-feira'], [64, 'sábado']];
export const DAY_ABBR = { 1: 'dom', 2: 'seg', 4: 'ter', 8: 'qua', 16: 'qui', 32: 'sex', 64: 'sáb' };
const REL = { 1: 'primeiro(a)', 2: 'segundo(a)', 4: 'terceiro(a)', 8: 'quarto(a)', 16: 'último(a)' };
export const MONTH_DAYS = [[1, 'domingo'], [2, 'segunda-feira'], [3, 'terça-feira'], [4, 'quarta-feira'], [5, 'quinta-feira'], [6, 'sexta-feira'], [7, 'sábado'], [8, 'dia'], [9, 'dia da semana'], [10, 'dia de fim de semana']];

// ---------------------------------------------------------------------------------------------
// Inteiros de data/hora do msdb
// ---------------------------------------------------------------------------------------------
/** 20261201 → '01/12/2026' ('' para 0). */
export function fmtRunDate(v) {
  const n = Number(v) || 0;
  if (!n) return '';
  return `${p2(n % 100)}/${p2(Math.floor(n / 100) % 100)}/${Math.floor(n / 10000)}`;
}
/** 183757 → '18:37:57'. */
export function fmtRunTime(v) {
  const n = Number(v) || 0;
  return `${p2(Math.floor(n / 10000) % 100)}:${p2(Math.floor(n / 100) % 100)}:${p2(n % 100)}`;
}
/** run_duration HHMMSS (inteiro) → '00:00:07' (ou '1.02:03:04' acima de 24 h → dias). */
export function fmtDuration(v) {
  const n = Number(v) || 0;
  const hh = Math.floor(n / 10000), mm = Math.floor(n / 100) % 100, ss = n % 100;
  return `${p2(hh)}:${p2(mm)}:${p2(ss)}`;
}
export const durationSeconds = (v) => { const n = Number(v) || 0; return Math.floor(n / 10000) * 3600 + (Math.floor(n / 100) % 100) * 60 + (n % 100); };
/** Date (JS) a partir de run_date + run_time; null se run_date=0. */
export function runDateTime(date, time) {
  const d = Number(date) || 0;
  if (!d) return null;
  const t = Number(time) || 0;
  return new Date(Math.floor(d / 10000), (Math.floor(d / 100) % 100) - 1, d % 100, Math.floor(t / 10000), Math.floor(t / 100) % 100, t % 100);
}
export const fmtDateTime = (date, time) => (Number(date) ? `${fmtRunDate(date)} ${fmtRunTime(time)}` : '');
/** '2026-12-01' (input date) ↔ 20261201 */
export const dateToInt = (iso) => (iso ? Number(String(iso).replace(/-/g, '')) : 0);
export const intToDate = (n) => { n = Number(n) || 0; return n ? `${Math.floor(n / 10000)}-${p2(Math.floor(n / 100) % 100)}-${p2(n % 100)}` : ''; };
/** '18:30:05' ↔ 183005 */
export const timeToInt = (t) => { const m = /^(\d{1,2}):(\d{2})(?::(\d{2}))?/.exec(String(t || '')); return m ? Number(m[1]) * 10000 + Number(m[2]) * 100 + Number(m[3] || 0) : 0; };
export const intToTime = (n) => fmtRunTime(n);

export const RUN_STATUS = { 0: 'Falha', 1: 'Êxito', 2: 'Nova tentativa', 3: 'Cancelado', 4: 'Em andamento', 5: 'Desconhecido' };
export const runStatusText = (v) => RUN_STATUS[Number(v)] ?? 'Desconhecido';

// ---------------------------------------------------------------------------------------------
// Agendas: formulário ⇄ freq_* ⇄ resumo
// ---------------------------------------------------------------------------------------------
/** Formulário padrão de uma agenda (Periódica, diária, uma vez às 00:00). */
export function defaultSchedule(todayInt = 0) {
  return {
    name: '', enabled: true, kind: 'recurring', // recurring | once | startup | idle
    freq: 'daily', // daily | weekly | monthly
    every: 1, weekDays: 2, // bitmask (segunda)
    monthMode: 'day', monthDay: 1, relInterval: 1, relDay: 1, // relInterval 1,2,4,8,16; relDay 1..10
    monthEvery: 1,
    daily: 'once', // once | repeat
    at: '00:00:00', subEvery: 1, subUnit: 'hour', // hour | minute | second
    from: '00:00:00', to: '23:59:59',
    startDate: todayInt, endDate: 99991231, noEnd: true,
    onceDate: todayInt, onceTime: '00:00:00',
  };
}

const SUBTYPE = { second: 2, minute: 4, hour: 8 };
const SUBNAME = { 2: 'second', 4: 'minute', 8: 'hour' };

/** Formulário → colunas de sp_add_schedule. */
export function scheduleToFreq(f) {
  const r = { freq_type: 4, freq_interval: 1, freq_subday_type: 1, freq_subday_interval: 0, freq_relative_interval: 0, freq_recurrence_factor: 0, active_start_date: f.startDate || 0, active_end_date: f.noEnd ? 99991231 : f.endDate, active_start_time: 0, active_end_time: 235959 };
  if (f.kind === 'startup') return { ...r, freq_type: 64, freq_interval: 0, active_start_date: f.startDate || 0, active_end_date: 99991231 };
  if (f.kind === 'idle') return { ...r, freq_type: 128, freq_interval: 0, active_start_date: f.startDate || 0, active_end_date: 99991231 };
  if (f.kind === 'once') return { ...r, freq_type: 1, freq_interval: 0, active_start_date: f.onceDate, active_end_date: 99991231, active_start_time: timeToInt(f.onceTime), active_end_time: 235959 };
  if (f.freq === 'daily') { r.freq_type = 4; r.freq_interval = Math.max(1, f.every | 0); r.freq_recurrence_factor = 0; }
  else if (f.freq === 'weekly') { r.freq_type = 8; r.freq_interval = f.weekDays | 0; r.freq_recurrence_factor = Math.max(1, f.every | 0); }
  else if (f.monthMode === 'day') { r.freq_type = 16; r.freq_interval = Math.min(31, Math.max(1, f.monthDay | 0)); r.freq_recurrence_factor = Math.max(1, f.monthEvery | 0); }
  else { r.freq_type = 32; r.freq_interval = f.relDay | 0; r.freq_relative_interval = f.relInterval | 0; r.freq_recurrence_factor = Math.max(1, f.monthEvery | 0); }
  if (f.daily === 'once') { r.freq_subday_type = 1; r.freq_subday_interval = 0; r.active_start_time = timeToInt(f.at); r.active_end_time = 235959; }
  else { r.freq_subday_type = SUBTYPE[f.subUnit]; r.freq_subday_interval = Math.max(1, f.subEvery | 0); r.active_start_time = timeToInt(f.from); r.active_end_time = timeToInt(f.to); }
  return r;
}

/** Colunas de sysschedules → formulário (ida e volta com scheduleToFreq). */
export function freqToSchedule(c, name = '', enabled = true) {
  const f = { ...defaultSchedule(0), name, enabled: !!enabled };
  const ft = Number(c.freq_type);
  f.startDate = Number(c.active_start_date) || 0;
  f.endDate = Number(c.active_end_date) || 99991231;
  f.noEnd = f.endDate >= 99991231;
  if (ft === 64) { f.kind = 'startup'; return f; }
  if (ft === 128) { f.kind = 'idle'; return f; }
  if (ft === 1) { f.kind = 'once'; f.onceDate = f.startDate; f.onceTime = intToTime(c.active_start_time); return f; }
  f.kind = 'recurring';
  const fi = Number(c.freq_interval), rf = Number(c.freq_recurrence_factor) || 1;
  if (ft === 4) { f.freq = 'daily'; f.every = fi || 1; }
  else if (ft === 8) { f.freq = 'weekly'; f.weekDays = fi; f.every = rf; }
  else if (ft === 16) { f.freq = 'monthly'; f.monthMode = 'day'; f.monthDay = fi || 1; f.monthEvery = rf; }
  else if (ft === 32) { f.freq = 'monthly'; f.monthMode = 'rel'; f.relDay = fi; f.relInterval = Number(c.freq_relative_interval) || 1; f.monthEvery = rf; }
  const st = Number(c.freq_subday_type);
  if (st === 2 || st === 4 || st === 8) { f.daily = 'repeat'; f.subUnit = SUBNAME[st]; f.subEvery = Number(c.freq_subday_interval) || 1; f.from = intToTime(c.active_start_time); f.to = intToTime(c.active_end_time); }
  else { f.daily = 'once'; f.at = intToTime(c.active_start_time); }
  return f;
}

const unitName = (u, n) => ({ hour: n === 1 ? 'hora' : 'horas', minute: n === 1 ? 'minuto' : 'minutos', second: n === 1 ? 'segundo' : 'segundos' })[u];

/** Texto de resumo como o SSMS ("Ocorre todos os dias a cada 15 minutos entre 00:00:00 e 23:59:59. A agenda será usada a partir de 01/12/2026."). */
export function scheduleSummary(f) {
  if (f.kind === 'startup') return 'Iniciar automaticamente quando o SQL Server Agent iniciar';
  if (f.kind === 'idle') return 'Iniciar sempre que as CPUs ficarem ociosas';
  if (f.kind === 'once') return `Ocorre uma vez em ${fmtRunDate(f.onceDate)} às ${f.onceTime}.`;
  let day;
  const every = Math.max(1, f.every | 0);
  if (f.freq === 'daily') day = every === 1 ? 'todos os dias' : `a cada ${every} dias`;
  else if (f.freq === 'weekly') {
    const names = DAYS.filter(([b]) => f.weekDays & b).map(([, n]) => n);
    const list = names.length > 1 ? `${names.slice(0, -1).join(', ')} e ${names[names.length - 1]}` : names[0] || '(nenhum dia)';
    day = `a cada ${every === 1 ? '' : every + ' '}${every === 1 ? 'semana' : 'semanas'} em ${list}`;
  } else {
    const me = Math.max(1, f.monthEvery | 0);
    const m = me === 1 ? 'todo mês' : `a cada ${me} meses`;
    day = f.monthMode === 'day' ? `no dia ${f.monthDay} de ${m}` : `no(a) ${REL[f.relInterval]} ${MONTH_DAYS.find(([k]) => k === f.relDay)?.[1] || ''} de ${m}`;
  }
  let s = `Ocorre ${day}`;
  if (f.daily === 'once') s += ` às ${f.at}`;
  else { const n = Math.max(1, f.subEvery | 0); s += ` a cada ${n === 1 ? '' : n + ' '}${unitName(f.subUnit, n)} entre ${f.from} e ${f.to}`; }
  s += '.';
  if (f.startDate) s += ` A agenda será usada a partir de ${fmtRunDate(f.startDate)}`;
  if (f.startDate && !f.noEnd) s += ` até ${fmtRunDate(f.endDate)}`;
  return f.startDate ? s + '.' : s;
}

export function validateSchedule(f) {
  if (!String(f.name || '').trim()) return 'O nome da agenda é obrigatório.';
  if (f.kind === 'recurring') {
    if (f.freq === 'weekly' && !(f.weekDays & 127)) return 'Selecione ao menos um dia da semana.';
    if (f.freq === 'monthly' && f.monthMode === 'day' && (f.monthDay < 1 || f.monthDay > 31)) return 'O dia do mês deve estar entre 1 e 31.';
    if (f.daily === 'repeat' && timeToInt(f.to) < timeToInt(f.from)) return 'O horário final deve ser posterior ao inicial.';
    if (!f.noEnd && f.endDate < f.startDate) return 'A data final deve ser posterior à data inicial.';
  }
  return null;
}

// ---------------------------------------------------------------------------------------------
// Etapas
// ---------------------------------------------------------------------------------------------
// Etapa interna: {_key, name, db, command, runAs, onSuccess, onSuccessKey, onFail, onFailKey, retries, retryInterval,
//                 outputFile, appendFile, logTable, appendTable, includeInHistory}
// O destino "Ir para a etapa N" fica guardado pela chave da etapa; o número vem da posição (id = índice + 1).
export const ACTIONS = [[3, 'Ir para a próxima etapa'], [1, 'Sair do trabalho relatando êxito'], [2, 'Sair do trabalho relatando falha'], [4, 'Ir para a etapa:']];

export const idOfKey = (steps, key) => steps.findIndex((s) => s._key === key) + 1;
export function actionText(act, key, steps = []) {
  const n = Number(act);
  if (n !== 4) return ACTIONS.find(([k]) => k === n)?.[1] || String(act);
  const id = idOfKey(steps, key);
  return id ? `Ir para a etapa ${id}: ${steps[id - 1].name}` : 'Ir para a etapa (não definida)';
}

export const newStepKey = (() => { let n = 0; return () => `n${++n}`; })();

/** Troca a etapa i com a vizinha (delta = -1 sobe, +1 desce); os destinos seguem as etapas porque são por chave. */
export function moveStep(steps, i, delta) {
  const j = i + delta;
  if (j < 0 || j >= steps.length) return steps;
  const next = steps.slice();
  [next[i], next[j]] = [next[j], next[i]];
  return next;
}
export function insertStep(steps, at, step) {
  const next = steps.slice();
  next.splice(at, 0, step);
  return next;
}
/** Remove a etapa i; quem apontava para ela passa a sair do trabalho (êxito/falha). */
export function removeStep(steps, i) {
  const key = steps[i]._key;
  return steps.filter((_, k) => k !== i).map((s) => ({
    ...s,
    onSuccess: Number(s.onSuccess) === 4 && s.onSuccessKey === key ? 1 : s.onSuccess,
    onFail: Number(s.onFail) === 4 && s.onFailKey === key ? 2 : s.onFail,
  }));
}

export function validateStep(st, steps, editingKey) {
  if (!String(st.name || '').trim()) return 'O nome da etapa é obrigatório.';
  if (steps.some((x) => x._key !== editingKey && x.name.toLowerCase() === st.name.trim().toLowerCase())) return `Já existe uma etapa chamada '${st.name.trim()}' neste trabalho.`;
  if (!String(st.command || '').trim()) return 'O comando da etapa não pode estar vazio.';
  if (Number(st.onSuccess) === 4 && !idOfKey(steps, st.onSuccessKey)) return 'Escolha a etapa de destino para o caso de êxito.';
  if (Number(st.onFail) === 4 && !idOfKey(steps, st.onFailKey)) return 'Escolha a etapa de destino para o caso de falha.';
  return null;
}

/** Argumentos de sp_add_jobstep/sp_update_jobstep. `steps` = lista completa (resolve destinos pela posição). */
export function stepArgs(st, steps) {
  const a = [
    `@step_name = ${qs(st.name)}`, `@subsystem = N'TSQL'`, `@command = ${qs(st.command)}`, `@database_name = ${qs(st.db || 'master')}`,
    `@on_success_action = ${st.onSuccess | 0}`, `@on_success_step_id = ${Number(st.onSuccess) === 4 ? idOfKey(steps, st.onSuccessKey) : 0}`,
    `@on_fail_action = ${st.onFail | 0}`, `@on_fail_step_id = ${Number(st.onFail) === 4 ? idOfKey(steps, st.onFailKey) : 0}`,
    `@retry_attempts = ${Math.max(0, st.retries | 0)}`, `@retry_interval = ${Math.max(0, st.retryInterval | 0)}`,
  ];
  if (st.outputFile) a.push(`@output_file_name = ${qs(st.outputFile)}`);
  a.push(`@flags = ${(st.appendFile ? 2 : 0) | (st.includeInHistory ? 4 : 0) | (st.logTable ? 8 : 0) | (st.appendTable ? 16 : 0)}`);
  if (st.runAs) a.push(`@database_user_name = ${qs(st.runAs)}`);
  return a;
}

/** Etapas originais × atuais → comandos (jobRef = `N'guid'` ou `@job_id`).
 *  Ordem: remoções (de trás para frente), inclusões na posição final, atualizações pelo número final. Se a ordem das etapas
 *  que sobraram mudou, apaga todas (@step_id = 0) e recria. */
export function stepsPlanSql(jobRef, orig, cur) {
  const out = [];
  const head = `EXEC msdb.dbo.sp_`;
  const add = (s, k) => `${head}add_jobstep @job_id = ${jobRef}, @step_id = ${k + 1}, ${stepArgs(s, cur).join(', ')}`;
  const curKeys = new Set(cur.map((s) => s._key));
  const kept = orig.filter((s) => curKeys.has(s._key)).map((s) => s._key);
  const keptNow = cur.filter((s) => kept.includes(s._key)).map((s) => s._key);
  if (JSON.stringify(kept) !== JSON.stringify(keptNow)) {
    out.push(`${head}delete_jobstep @job_id = ${jobRef}, @step_id = 0`);
    cur.forEach((s, k) => out.push(add(s, k)));
    return out;
  }
  const origByKey = new Map(orig.map((s) => [s._key, s]));
  orig.map((s, k) => [s, k + 1]).filter(([s]) => !curKeys.has(s._key)).reverse().forEach(([, id]) => out.push(`${head}delete_jobstep @job_id = ${jobRef}, @step_id = ${id}`));
  cur.forEach((s, k) => { if (!origByKey.has(s._key)) out.push(add(s, k)); });
  cur.forEach((s, k) => {
    const o = origByKey.get(s._key);
    if (o && JSON.stringify(stepArgs(o, orig)) !== JSON.stringify(stepArgs(s, cur))) out.push(`${head}update_jobstep @job_id = ${jobRef}, @step_id = ${k + 1}, ${stepArgs(s, cur).join(', ')}`);
  });
  return out;
}

// ---------------------------------------------------------------------------------------------
// Agendas, operadores, alertas, notificações
// ---------------------------------------------------------------------------------------------
const bit = (v) => (v ? 1 : 0);

export function scheduleArgs(f) {
  const c = scheduleToFreq(f);
  return [`@enabled = ${bit(f.enabled)}`, ...Object.entries(c).map(([k, v]) => `@${k} = ${v | 0}`)];
}
export const addScheduleSql = (f) => `EXEC msdb.dbo.sp_add_schedule @schedule_name = ${qs(f.name)}, ${scheduleArgs(f).join(', ')}`;
export const updateScheduleSql = (id, f) => `EXEC msdb.dbo.sp_update_schedule @schedule_id = ${id | 0}, @new_name = ${qs(f.name)}, ${scheduleArgs(f).join(', ')}`;

export const NOTIFY_LEVELS = [[0, 'Nunca'], [1, 'Quando o trabalho for bem-sucedido'], [2, 'Quando o trabalho falhar'], [3, 'Quando o trabalho for concluído']];

export const pagerDayMask = (days) => DAYS.reduce((m, [b], i) => m | (days[i] ? b : 0), 0);
export const pagerDays = (mask) => DAYS.map(([b]) => !!(Number(mask) & b));

export function operatorArgs(o) {
  const a = [`@enabled = ${bit(o.enabled)}`, `@email_address = ${qs(o.email || '')}`, `@pager_address = ${qs(o.pager || '')}`, `@pager_days = ${o.pagerDays | 0}`];
  if (o.pagerDays) a.push(`@weekday_pager_start_time = ${o.wdStart | 0}`, `@weekday_pager_end_time = ${o.wdEnd | 0}`, `@saturday_pager_start_time = ${o.saStart | 0}`, `@saturday_pager_end_time = ${o.saEnd | 0}`, `@sunday_pager_start_time = ${o.suStart | 0}`, `@sunday_pager_end_time = ${o.suEnd | 0}`);
  return a;
}
export const addOperatorSql = (o) => `EXEC msdb.dbo.sp_add_operator @name = ${qs(o.name)}, ${operatorArgs(o).join(', ')}`;
export const updateOperatorSql = (orig, o) => `EXEC msdb.dbo.sp_update_operator @name = ${qs(orig)}${o.name !== orig ? `, @new_name = ${qs(o.name)}` : ''}, ${operatorArgs(o).join(', ')}`;

/** a: {name, enabled, kind:'severity'|'message', severity, messageId, db, keyword, delay, includeText:{email,pager}, extra, jobName} */
export function alertArgs(a) {
  const x = [`@enabled = ${bit(a.enabled)}`, `@delay_between_responses = ${Math.max(0, a.delay | 0)}`];
  if (a.kind === 'message') x.push(`@message_id = ${a.messageId | 0}`, '@severity = 0'); else x.push(`@severity = ${a.severity | 0}`, '@message_id = 0');
  if (a.db) x.push(`@database_name = ${qs(a.db)}`);
  if (a.keyword) x.push(`@event_description_keyword = ${qs(a.keyword)}`);
  x.push(`@include_event_description_in = ${(a.includeEmail ? 1 : 0) | (a.includePager ? 2 : 0)}`);
  if (a.extra) x.push(`@notification_message = ${qs(a.extra)}`);
  if (a.jobName) x.push(`@job_name = ${qs(a.jobName)}`);
  return x;
}
export const addAlertSql = (a) => `EXEC msdb.dbo.sp_add_alert @name = ${qs(a.name)}, ${alertArgs(a).join(', ')}`;
export const updateAlertSql = (orig, a) => `EXEC msdb.dbo.sp_update_alert @name = ${qs(orig)}${a.name !== orig ? `, @new_name = ${qs(a.name)}` : ''}, ${alertArgs(a).join(', ')}`;
/** method: bitmask 1 e-mail, 2 pager, 4 net send */
export const notificationSql = (kind, alert, op, method) => `EXEC msdb.dbo.sp_${kind}_notification @alert_name = ${qs(alert)}, @operator_name = ${qs(op)}${kind === 'delete' ? '' : `, @notification_method = ${method | 0}`}`;

/** Diff de notificações [{op, method}] → comandos. */
export function notificationsDiff(alert, orig, cur) {
  const o = new Map(orig.map((n) => [n.op.toLowerCase(), n])), c = new Map(cur.filter((n) => n.method).map((n) => [n.op.toLowerCase(), n]));
  const out = [];
  for (const [k, n] of c) {
    if (!o.has(k)) out.push(notificationSql('add', alert, n.op, n.method));
    else if (o.get(k).method !== n.method) out.push(notificationSql('update', alert, n.op, n.method));
  }
  for (const [k, n] of o) if (!c.has(k)) out.push(notificationSql('delete', alert, n.op));
  return out;
}


// ---------------------------------------------------------------------------------------------
// Histórico e monitor (puro)
// ---------------------------------------------------------------------------------------------
const num = (v) => (v == null || v === '' ? 0 : Number(v));
const str = (v) => (v == null ? '' : String(v));
/** rows ordenadas por instance_id crescente → execuções [{outcome, steps[], jobId, jobName}] mais recentes primeiro. */
export function groupRuns(rows) {
  const pending = new Map();
  const runs = [];
  for (const r of rows) {
    const key = r.job_id;
    if (num(r.step_id) !== 0) {
      if (!pending.has(key)) pending.set(key, []);
      pending.get(key).push(r);
      continue;
    }
    runs.push({ jobId: key, jobName: str(r.job_name), outcome: r, steps: pending.get(key) || [] });
    pending.delete(key);
  }
  for (const [key, steps] of pending) runs.push({ jobId: key, jobName: str(steps[0].job_name), outcome: null, steps });
  const order = (x) => num((x.outcome || x.steps[x.steps.length - 1]).instance_id);
  return runs.sort((a, b) => order(b) - order(a));
}
export const runWhen = (run) => { const r = run.outcome || run.steps[0]; return runDateTime(r.run_date, r.run_time); };
const dayStart = (iso) => (iso ? new Date(iso + 'T00:00:00') : null);
const dayEnd = (iso) => (iso ? new Date(iso + 'T23:59:59') : null);

/** filtro: {from, to (yyyy-mm-dd), result: ''|'ok'|'fail', name} */
export function filterRuns(runs, f) {
  const from = dayStart(f.from), to = dayEnd(f.to), nm = (f.name || '').trim().toLowerCase();
  return runs.filter((r) => {
    const t = runWhen(r);
    if (from && t < from) return false;
    if (to && t > to) return false;
    const st = r.outcome ? num(r.outcome.run_status) : 4;
    if (f.result === 'ok' && st !== 1) return false;
    if (f.result === 'fail' && st !== 0) return false;
    if (nm && !r.jobName.toLowerCase().includes(nm)) return false;
    return true;
  });
}
const csvCell = (v) => `"${String(v ?? '').replace(/"/g, '""')}"`;
export function historyCsv(runs) {
  const head = ['Data', 'ID da Etapa', 'Servidor', 'Nome do Trabalho', 'Nome da Etapa', 'Resultado', 'Mensagem', 'Duração', 'Tentativas'];
  const out = [head.map(csvCell).join(';')];
  for (const r of runs) {
    for (const x of [...(r.outcome ? [r.outcome] : []), ...r.steps.slice().reverse()]) {
      out.push([fmtDateTime(x.run_date, x.run_time), num(x.step_id), str(x.server) || '(local)', r.jobName, str(x.step_name), runStatusText(x.run_status), str(x.message), fmtDuration(x.run_duration), num(x.retries_attempted)].map(csvCell).join(';'));
    }
  }
  return '\ufeff' + out.join('\r\n');
}

const EXEC_STATUS = { 1: 'Em execução', 2: 'Aguardando thread', 3: 'Entre tentativas', 4: 'Ocioso', 5: 'Suspenso', 7: 'Executando ação de conclusão' };
export const execStatusText = (v) => EXEC_STATUS[Number(v)] ?? 'Ocioso';

/** Linha do monitor a partir de uma linha de sp_help_job. */
export function activityRow(r, catIds = new Map()) {
  const next = num(r.next_run_date) ? fmtDateTime(r.next_run_date, r.next_run_time) : '';
  return {
    name: str(r.name), enabled: num(r.enabled) === 1, status: execStatusText(r.current_execution_status), running: [1, 2, 3, 7].includes(num(r.current_execution_status)),
    lastOutcome: num(r.last_run_date) ? runStatusText(r.last_run_outcome) : 'Desconhecido', lastRun: num(r.last_run_date) ? fmtDateTime(r.last_run_date, r.last_run_time) : '',
    nextRun: next, category: str(r.category), executable: num(r.has_step) > 0, scheduled: num(r.has_schedule) > 0, categoryId: catIds.get(str(r.category)) ?? '',
  };
}


export { qn, qs };

// ---------------------------------------------------------------------------------------------
// Trabalho (plano de salvamento)
// ---------------------------------------------------------------------------------------------
/** Objeto de trabalho "limpo" do formulário (também o formato do estado original). */
export function emptyJob() {
  return {
    name: '', owner: '', category: '[Uncategorized (Local)]', description: '', enabled: true, startKey: '', steps: [], schedules: [], local: true,
    eventlog: 2, deleteLevel: 0, email: { level: 0, op: '' }, page: { level: 0, op: '' }, netsend: { level: 0, op: '' },
  };
}
const notifyArg = (kind, n) => `@notify_level_${kind} = ${n.level | 0}, @notify_${kind}_operator_name = ${qs(n.level ? n.op : '')}`;
const sameNotify = (a, b) => (a?.level | 0) === (b?.level | 0) && (a?.op || '') === (b?.op || '');

/** Argumentos de sp_add_job (todos) ou sp_update_job (só o que mudou). */
export function jobMainArgs(cur, orig) {
  const a = [];
  const put = (changed, s) => { if (!orig || changed) a.push(s); };
  put(cur.enabled !== orig?.enabled, `@enabled = ${bit(cur.enabled)}`);
  put(cur.description !== orig?.description, `@description = ${qs(cur.description)}`);
  if (cur.category && (!orig || cur.category !== orig.category)) a.push(`@category_name = ${qs(cur.category)}`);
  if (cur.owner && (!orig || cur.owner !== orig.owner)) a.push(`@owner_login_name = ${qs(cur.owner)}`);
  put(cur.eventlog !== orig?.eventlog, `@notify_level_eventlog = ${cur.eventlog | 0}`);
  for (const k of ['email', 'page', 'netsend']) put(!sameNotify(cur[k], orig?.[k]), notifyArg(k, cur[k]));
  put(cur.deleteLevel !== orig?.deleteLevel, `@delete_level = ${cur.deleteLevel | 0}`);
  return a;
}

const SERVER = `@server_name = N'(local)'`;

/** Lote (um comando por passo, exceto os que dependem de variável) do que mudou no trabalho.
 *  jobId = GUID do trabalho existente (null para novo). orig = estado original (null para novo).
 *  cur.schedules: [{key, id, name, form, enabled}] (id 0 = nova); orig.schedules idem. */
export function jobPlanBatches(jobId, orig, cur) {
  const isNew = !orig;
  const ref = isNew ? '@job_id' : qs(jobId);
  const batches = [];
  const E = 'EXEC msdb.dbo.';
  const main = jobMainArgs(cur, orig);
  if (isNew) batches.push(`${E}sp_add_job @job_name = ${qs(cur.name)}, ${main.join(', ')}, @job_id = @job_id OUTPUT`);
  else {
    const upd = [...(cur.name !== orig.name ? [`@new_name = ${qs(cur.name)}`] : []), ...main];
    if (upd.length) batches.push(`${E}sp_update_job @job_id = ${ref}, ${upd.join(', ')}`);
  }
  batches.push(...stepsPlanSql(ref, orig?.steps || [], cur.steps));
  const startId = idOfKey(cur.steps, cur.startKey) || (cur.steps.length ? 1 : 0);
  const origStart = orig ? idOfKey(orig.steps, orig.startKey) || (orig.steps.length ? 1 : 0) : 1;
  if (startId && startId !== origStart && (cur.steps.length)) batches.push(`${E}sp_update_job @job_id = ${ref}, @start_step_id = ${startId}`);

  const origById = new Map((orig?.schedules || []).filter((x) => x.id).map((x) => [x.id, x]));
  const curIds = new Set(cur.schedules.filter((x) => x.id).map((x) => x.id));
  for (const o of orig?.schedules || []) if (o.id && !curIds.has(o.id)) batches.push(`${E}sp_detach_schedule @job_id = ${ref}, @schedule_id = ${o.id}, @delete_unused_schedule = 1`);
  for (const sc of cur.schedules) {
    if (!sc.id) batches.push(`${E}sp_add_schedule @schedule_name = ${qs(sc.form.name)}, ${scheduleArgs(sc.form).join(', ')}, @schedule_id = @sid OUTPUT\n${E}sp_attach_schedule @job_id = ${ref}, @schedule_id = @sid`);
    else if (!origById.has(sc.id)) {
      batches.push(`${E}sp_attach_schedule @job_id = ${ref}, @schedule_id = ${sc.id}`);
      if (sc.dirty) batches.push(updateScheduleSql(sc.id, sc.form));
    } else if (sc.dirty) batches.push(updateScheduleSql(sc.id, sc.form));
  }
  if (isNew ? cur.local : cur.local !== orig.local) batches.push(`${E}${cur.local ? 'sp_add_jobserver' : 'sp_delete_jobserver'} @job_id = ${ref}, ${SERVER}`);

  if (!isNew) return batches;
  const needSid = cur.schedules.some((x) => !x.id);
  const head = `DECLARE @job_id uniqueidentifier${needSid ? ', @sid int' : ''}`;
  return [[head, ...batches].join('\n')];
}
