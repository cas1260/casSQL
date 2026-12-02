// Teste ponta a ponta contra um casSQL real através do backend casstudio (NÃO roda no run.mjs: não termina em .test.mjs).
// Uso: node casStudio/ui/tests/admin-sec.e2e.mjs <url-do-casstudio-com-?t=token> [senha-sa]
// Exige: casSQL em 127.0.0.1:14349 (sa) e `casstudio --no-window -S 127.0.0.1,14349 -U sa --port N` rodando.
import assert from 'node:assert/strict';
import * as S from '../js/admin/security-sql.js';
import * as A from '../js/admin/agent-sql.js';

const url = new URL(process.argv[2] || '');
const token = url.searchParams.get('t');
const base = url.origin;
const password = process.argv[3] || 'Studio#Teste2026';
const post = async (path, body) => {
  const r = await fetch(base + path, { method: 'POST', headers: { 'Content-Type': 'application/json', 'X-Studio-Token': token }, body: JSON.stringify(body) });
  const j = await r.json();
  if (!j.ok) throw new Error(j.error);
  return j;
};
const { conn } = await post('/api/connect', { host: '127.0.0.1', port: 14349, user: 'sa', password, database: 'master' });
const exec = async (sql, db) => {
  const r = await post('/api/exec', { conn, sql, ...(db ? { db } : {}) });
  const err = r.messages.find((m) => m.kind === 'error');
  if (err) throw new Error(`${err.text}\n--- ${sql}`);
  return r;
};
const rows = async (sql, db) => {
  const r = await exec(sql, db);
  const res = r.results[0];
  return res ? res.rows.map((row) => Object.fromEntries(res.columns.map((c, i) => [c.name, row[i]]))) : [];
};
const run = async (plan) => { for (const p of plan) await exec(p.sql, p.db); };
const log = (m) => console.log('  ok -', m);
const T = { l: 'e2e_login', l2: 'e2e_login_b', db: 'e2e_sec', role: 'e2e_role', sr: 'e2e_srvrole', cr: 'e2e_cred', job: 'e2e_job', op: 'e2e_oper', al: 'e2e_alert', sch: 'e2e_sch' };

async function cleanup() {
  const tryq = async (sql, db) => { try { await exec(sql, db); } catch { /* já não existe */ } };
  await tryq(`EXEC msdb.dbo.sp_delete_job @job_name = N'${T.job}', @delete_history = 1, @delete_unused_schedule = 1`);
  await tryq(`EXEC msdb.dbo.sp_delete_alert @name = N'${T.al}'`);
  await tryq(`EXEC msdb.dbo.sp_delete_operator @name = N'${T.op}'`);
  await tryq(`DROP DATABASE [${T.db}]`);
  await tryq(`DROP LOGIN [${T.l}]`); await tryq(`DROP LOGIN [${T.l2}]`);
  await tryq(`DROP SERVER ROLE [${T.sr}]`);
}
await cleanup();

try {
  // ------------------------------------------------------------------ logon + funções + mapeamento + permissões
  await exec(`CREATE DATABASE [${T.db}]`);
  await exec(`CREATE SERVER ROLE [${T.sr}]`);
  const create = { name: T.l, password: "Ab#c'123456", defaultDb: 'master', defaultLang: 'us_english', checkPolicy: true, checkExpiration: false, mustChange: false };
  assert.equal(S.validateLogin({ ...create, confirm: create.password }, true), null);
  await exec(S.createLoginSql(create));
  let [lg] = await rows(`SELECT p.name, p.is_disabled, l.is_policy_checked, l.is_expiration_checked FROM sys.server_principals p JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.name = N'${T.l}'`);
  assert.equal(lg.is_policy_checked, '1'); assert.equal(lg.is_expiration_checked, '0');
  log('CREATE LOGIN com senha com aspas e política');

  const orig = { name: T.l, disabled: false, defaultDb: 'master', defaultLang: 'us_english', checkPolicy: true, checkExpiration: false, credential: '' };
  const plan = [];
  for (const q of S.alterLoginSql(orig, { ...orig, checkPolicy: false, disabled: true })) plan.push(S.step(null, q));
  for (const q of S.serverRolesSql(T.l, [], ['dbcreator', T.sr])) plan.push(S.step(null, q));
  for (const q of S.permDiffSql({ kind: 'server' }, T.l, {}, { 'VIEW SERVER STATE': 'G', 'ALTER ANY LOGIN': 'W', SHUTDOWN: 'D' })) plan.push(S.step(null, q));
  for (const p of S.mappingPlan(T.l, [{ db: T.db, mapped: true, origUser: '', user: 'u_e2e', schema: 'dbo', roles: { orig: [], cur: ['db_datareader'] } }])) plan.push(p);
  await run(plan);
  [lg] = await rows(`SELECT p.is_disabled, l.is_policy_checked FROM sys.server_principals p JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.name = N'${T.l}'`);
  assert.equal(lg.is_disabled, '1'); assert.equal(lg.is_policy_checked, '0');
  const sroles = await rows(`SELECT r.name FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id JOIN sys.server_principals x ON x.principal_id = m.member_principal_id WHERE x.name = N'${T.l}' ORDER BY r.name`);
  assert.deepEqual(sroles.map((r) => r.name), ['dbcreator', T.sr]);
  const sperm = await rows(`SELECT permission_name, state FROM sys.server_permissions p JOIN sys.server_principals x ON x.principal_id = p.grantee_principal_id WHERE x.name = N'${T.l}' AND permission_name <> 'CONNECT SQL' ORDER BY permission_name`);
  assert.deepEqual(sperm.map((r) => [r.permission_name, r.state]), [['ALTER ANY LOGIN', 'W'], ['SHUTDOWN', 'D'], ['VIEW SERVER STATE', 'G']]);
  const urow = await rows(`SELECT u.name, u.default_schema_name FROM sys.database_principals u WHERE u.sid = (SELECT sid FROM sys.server_principals WHERE name = N'${T.l}')`, T.db);
  assert.deepEqual(urow.map((r) => r.name), ['u_e2e']);
  const mem = await rows(`SELECT r.name FROM sys.database_role_members m JOIN sys.database_principals r ON r.principal_id = m.role_principal_id JOIN sys.database_principals u ON u.principal_id = m.member_principal_id WHERE u.name = N'u_e2e'`, T.db);
  assert.deepEqual(mem.map((r) => r.name), ['db_datareader']);
  log('ALTER LOGIN + funções de servidor + permissões de servidor + usuário mapeado com função de banco');

  // diff de volta: remove função, revoga permissão, desmapeia
  const plan2 = [];
  for (const q of S.serverRolesSql(T.l, ['dbcreator', T.sr], [T.sr])) plan2.push(S.step(null, q));
  for (const q of S.permDiffSql({ kind: 'server' }, T.l, { 'VIEW SERVER STATE': 'G', 'ALTER ANY LOGIN': 'W', SHUTDOWN: 'D' }, { 'VIEW SERVER STATE': 'D', 'ALTER ANY LOGIN': 'G' })) plan2.push(S.step(null, q));
  for (const p of S.mappingPlan(T.l, [{ db: T.db, mapped: false, origUser: 'u_e2e' }])) plan2.push(p);
  await run(plan2);
  const left = await rows(`SELECT permission_name, state FROM sys.server_permissions p JOIN sys.server_principals x ON x.principal_id = p.grantee_principal_id WHERE x.name = N'${T.l}' AND permission_name <> 'CONNECT SQL' ORDER BY permission_name`);
  assert.deepEqual(left.map((r) => [r.permission_name, r.state]), [['ALTER ANY LOGIN', 'G'], ['VIEW SERVER STATE', 'D']]);
  assert.equal((await rows(`SELECT name FROM sys.database_principals WHERE name = N'u_e2e'`, T.db)).length, 0);
  log('REVOKE GRANT OPTION / DENY / DROP USER pelos diffs');

  // ------------------------------------------------------------------ função de banco, esquema, usuário, objetos
  await exec(S.createUserSql({ type: 'nologin', name: 'u_sem', schema: 'dbo' }), T.db);
  await exec(S.createUserSql({ type: 'login', name: 'u_lg', login: T.l, schema: 'dbo' }), T.db);
  await run([S.step(T.db, S.createRoleSql(T.role, 'dbo')), S.step(T.db, S.createSchemaSql(T.sch, 'u_lg'))]);
  await exec(`CREATE TABLE [${T.sch}].[t1] (id int primary key, a varchar(10), b int)`, T.db);
  await exec(`CREATE PROCEDURE [${T.sch}].[p1] AS SELECT 1`, T.db);
  const rp = [];
  for (const q of S.roleMembersSql('db', T.role, [], ['u_sem', 'u_lg'])) rp.push(S.step(T.db, q));
  for (const q of S.permDiffSql({ kind: 'object', schema: T.sch, name: 't1' }, T.role, {}, { SELECT: 'W', INSERT: 'G', DELETE: 'D' })) rp.push(S.step(T.db, q));
  for (const q of S.permDiffSql({ kind: 'object', schema: T.sch, name: 't1' }, 'u_sem', {}, { SELECT: 'G' }, ['a', 'b'])) rp.push(S.step(T.db, q));
  for (const q of S.permDiffSql({ kind: 'object', schema: T.sch, name: 'p1' }, 'u_sem', {}, { EXECUTE: 'G' })) rp.push(S.step(T.db, q));
  for (const q of S.permDiffSql({ kind: 'schema', name: T.sch }, 'u_sem', {}, { 'VIEW DEFINITION': 'G', SELECT: 'G' })) rp.push(S.step(T.db, q));
  for (const q of S.extPropsSql([['SCHEMA', T.sch]], [], [{ name: 'MS_Description', value: "descrição 'e2e'" }])) rp.push(S.step(T.db, q));
  await run(rp);
  const perms = await rows(`SELECT g.name AS grantee, p.class, p.minor_id, p.permission_name, p.state FROM sys.database_permissions p JOIN sys.database_principals g ON g.principal_id = p.grantee_principal_id WHERE g.name IN (N'${T.role}', N'u_sem') AND p.permission_name <> 'CONNECT' ORDER BY g.name, p.class, p.permission_name, p.minor_id`);
  const flat = perms.map((r) => `${r.grantee}:${r.class}:${r.minor_id}:${r.permission_name}:${r.state}`);
  for (const want of [`${T.role}:1:0:SELECT:W`, `${T.role}:1:0:INSERT:G`, `${T.role}:1:0:DELETE:D`, 'u_sem:1:2:SELECT:G', 'u_sem:1:3:SELECT:G', 'u_sem:1:0:EXECUTE:G', 'u_sem:3:0:SELECT:G', 'u_sem:3:0:VIEW DEFINITION:G']) assert.ok(flat.includes(want), `faltou ${want} em ${JSON.stringify(flat)}`);
  const ext = await rows(`SELECT name, CAST(value AS nvarchar(100)) AS v FROM sys.extended_properties WHERE class = 3 AND major_id = SCHEMA_ID(N'${T.sch}')`, T.db);
  assert.deepEqual(ext.map((r) => [r.name, r.v]), [['MS_Description', "descrição 'e2e'"]]);
  log('função de banco + membros + permissões de objeto/coluna/esquema + propriedade estendida');

  // owner do esquema, usuário e leitura inversa
  // Limitação conhecida do casSQL: CREATE SCHEMA ... AUTHORIZATION e ALTER AUTHORIZATION são aceitos mas o proprietário não é gravado.
  // A UI lê de volta (verifyOwners) e avisa; aqui só registramos o comportamento do servidor.
  const sch = await rows(`SELECT o.name AS owner FROM sys.schemas s JOIN sys.database_principals o ON o.principal_id = s.principal_id WHERE s.name = N'${T.sch}'`, T.db);
  log(`proprietário do esquema após CREATE SCHEMA AUTHORIZATION [u_lg]: ${sch[0].owner} (${sch[0].owner === 'u_lg' ? 'gravado' : 'o casSQL não grava o proprietário; a UI avisa'})`);
  await exec(S.authorizeSql('SCHEMA', T.sch, 'dbo'), T.db);
  const au = S.alterUserSql({ name: 'u_sem', schema: 'dbo', login: '' }, { name: 'u_sem2', schema: T.sch, login: '' });
  await run(au.statements.map((q) => S.step(T.db, q)));
  assert.equal((await rows(`SELECT default_schema_name AS s FROM sys.database_principals WHERE name = N'u_sem2'`, T.db))[0].s, T.sch);
  log('ALTER AUTHORIZATION ON SCHEMA, ALTER USER (nome + esquema padrão)');

  // permissões efetivas via EXECUTE AS USER (mesmo SQL do diálogo)
  const eff = await post('/api/exec', { conn, db: T.db, sql: `EXECUTE AS USER = N'u_sem2'; SELECT HAS_PERMS_BY_NAME(N'[${T.sch}].[t1]', 'OBJECT', 'SELECT') AS [SELECT]; REVERT;` });
  assert.ok(eff.results[0], 'EXECUTE AS USER devolve resultado');
  log(`permissões efetivas: SELECT=${eff.results[0].rows[0][0]}`);

  // excluir esquema com objetos → mensagem do servidor
  await assert.rejects(exec(`DROP SCHEMA [${T.sch}]`, T.db), /schema|referenced/i);
  log('DROP SCHEMA com objetos → erro do servidor repassado');

  // credencial: se o servidor recusar, a mensagem chega
  try { await exec(S.credentialSql(null, { name: T.cr, identity: 'ident', secret: 's' })); await exec(`DROP CREDENTIAL [${T.cr}]`); log('CREATE/DROP CREDENTIAL aceitos'); }
  catch (e) { log(`CREATE CREDENTIAL recusado pelo casSQL (a UI mostra esta mensagem): ${String(e.message).split('\n')[0]}`); }

  // ------------------------------------------------------------------ Agent
  const mk = (n, extra = {}) => ({ _key: n, name: n, db: 'master', command: `SELECT '${n}'`, runAs: '', onSuccess: 3, onSuccessKey: '', onFail: 2, onFailKey: '', retries: 0, retryInterval: 0, outputFile: '', appendFile: false, logTable: false, appendTable: false, includeInHistory: false, ...extra });
  const today = (() => { const d = new Date(); return d.getFullYear() * 10000 + (d.getMonth() + 1) * 100 + d.getDate(); })();
  const sched = { ...A.defaultSchedule(today), name: T.sch + '_ag', daily: 'repeat', subUnit: 'minute', subEvery: 15, from: '00:00:00', to: '23:59:59' };
  const job = { ...A.emptyJob(), name: T.job, owner: 'sa', description: "trabalho 'e2e'", steps: [mk('passo1'), mk('passo2', { onSuccess: 1 })], schedules: [{ id: 0, name: sched.name, form: sched, dirty: true }], local: true };
  job.startKey = 'passo1';
  const batches = A.jobPlanBatches(null, null, job);
  assert.equal(batches.length, 1);
  await exec(batches[0], 'msdb');
  const [j] = await rows(`SELECT CAST(job_id AS nvarchar(36)) AS id, enabled, description, start_step_id FROM msdb.dbo.sysjobs WHERE name = N'${T.job}'`);
  assert.equal(j.description, "trabalho 'e2e'");
  const steps = await rows(`SELECT step_id, step_name, on_success_action FROM msdb.dbo.sysjobsteps WHERE job_id = CAST(N'${j.id}' AS uniqueidentifier) ORDER BY step_id`);
  assert.deepEqual(steps.map((r) => [r.step_id, r.step_name, r.on_success_action]), [['1', 'passo1', '3'], ['2', 'passo2', '1']]);
  const sc = await rows(`SELECT sc.freq_type, sc.freq_subday_type, sc.freq_subday_interval, sc.active_start_date FROM msdb.dbo.sysjobschedules js JOIN msdb.dbo.sysschedules sc ON sc.schedule_id = js.schedule_id WHERE js.job_id = CAST(N'${j.id}' AS uniqueidentifier)`);
  assert.deepEqual(sc.map((r) => [r.freq_type, r.freq_subday_type, r.freq_subday_interval, r.active_start_date]), [['4', '4', '15', String(today)]]);
  log('sp_add_job + 2 etapas + agenda a cada 15 min + destino local em um lote');

  // volta do banco para o formulário: a agenda lida gera o mesmo resumo
  const [full] = await rows(`SELECT * FROM msdb.dbo.sysschedules WHERE name = N'${sched.name}'`);
  const back = A.freqToSchedule(full, full.name, full.enabled === '1');
  assert.equal(A.scheduleSummary(back), A.scheduleSummary(sched));
  log(`resumo lido do msdb: ${A.scheduleSummary(back)}`);

  // edição: renomeia etapa, muda o comando, inclui uma 3ª etapa na posição 2, remove a agenda
  const origJob = { ...job, id: j.id, steps: job.steps.map((x) => ({ ...x })), schedules: [{ id: Number((await rows(`SELECT schedule_id FROM msdb.dbo.sysschedules WHERE name = N'${sched.name}'`))[0].schedule_id), name: sched.name, form: sched, dirty: false }] };
  const cur = JSON.parse(JSON.stringify(origJob));
  cur.steps[0].command = 'SELECT 100';
  cur.steps = A.insertStep(cur.steps, 1, mk('inserida', { onFail: 1 }));
  cur.schedules = [];
  cur.enabled = false;
  const ed = A.jobPlanBatches(j.id, origJob, cur);
  for (const b of ed) await exec(b, 'msdb');
  const steps2 = await rows(`SELECT step_id, step_name, command FROM msdb.dbo.sysjobsteps WHERE job_id = CAST(N'${j.id}' AS uniqueidentifier) ORDER BY step_id`);
  assert.deepEqual(steps2.map((r) => [r.step_id, r.step_name]), [['1', 'passo1'], ['2', 'inserida'], ['3', 'passo2']]);
  assert.equal(steps2[0].command, 'SELECT 100');
  assert.equal((await rows(`SELECT enabled FROM msdb.dbo.sysjobs WHERE name = N'${T.job}'`))[0].enabled, '0');
  assert.equal((await rows(`SELECT COUNT(*) AS c FROM msdb.dbo.sysjobschedules WHERE job_id = CAST(N'${j.id}' AS uniqueidentifier)`))[0].c, '0');
  log('edição: etapa inserida no meio, comando alterado, agenda desanexada, trabalho desabilitado');

  // reordenação (apaga e recria)
  const origJ2 = JSON.parse(JSON.stringify(cur)); origJ2.id = j.id;
  const cur2 = JSON.parse(JSON.stringify(cur));
  cur2.steps = A.moveStep(A.moveStep(cur2.steps, 2, -1), 1, -1); // como o botão ↑ duas vezes: passo2 sobe até o topo
  for (const b of A.jobPlanBatches(j.id, origJ2, cur2)) await exec(b, 'msdb');
  assert.deepEqual((await rows(`SELECT step_name FROM msdb.dbo.sysjobsteps WHERE job_id = CAST(N'${j.id}' AS uniqueidentifier) ORDER BY step_id`)).map((r) => r.step_name), ['passo2', 'passo1', 'inserida']);
  log('reordenação de etapas');

  // iniciar e histórico
  await exec(`EXEC msdb.dbo.sp_update_job @job_name = N'${T.job}', @enabled = 1`, 'msdb');
  await exec(`EXEC msdb.dbo.sp_start_job @job_name = N'${T.job}', @step_name = N'passo1'`, 'msdb');
  const hist = await rows(`SELECT h.instance_id, CAST(h.job_id AS nvarchar(36)) AS job_id, j.name AS job_name, h.step_id, h.step_name, h.message, h.run_status, h.run_date, h.run_time, h.run_duration, h.retries_attempted, h.server FROM msdb.dbo.sysjobhistory h LEFT JOIN msdb.dbo.sysjobs j ON j.job_id = h.job_id WHERE j.name = N'${T.job}' ORDER BY h.instance_id`, 'msdb');
  // ordem atual: passo2 (sai com êxito) → 1 etapa + resultado. O casSQL ignora @step_name: sempre começa na etapa 1 (a UI avisa).
  assert.equal(hist.length, 2, `histórico: ${hist.length} linhas`);
  assert.equal(hist[0].step_name, 'passo2');
  const { groupRuns, filterRuns, historyCsv, activityRow } = A;
  const runs = groupRuns(hist);
  assert.equal(runs.length, 1);
  assert.equal(runs[0].outcome.run_status, '1');
  assert.equal(runs[0].steps.length, 1);
  assert.equal(filterRuns(runs, { result: 'fail' }).length, 0);
  assert.equal(filterRuns(runs, { result: 'ok', name: 'E2E' }).length, 1);
  assert.match(historyCsv(runs), /Êxito/);
  log(`histórico: ${runs[0].steps.length} etapas + resultado "${A.runStatusText(runs[0].outcome.run_status)}" em ${A.fmtDateTime(runs[0].outcome.run_date, runs[0].outcome.run_time)} (${A.fmtDuration(runs[0].outcome.run_duration)})`);
  const act = await rows('EXEC msdb.dbo.sp_help_job', 'msdb');
  const mine = act.find((r) => r.name === T.job);
  const ar = activityRow(mine);
  assert.equal(ar.name, T.job); assert.equal(ar.enabled, true); assert.equal(ar.status, 'Ocioso'); assert.equal(ar.lastOutcome, 'Êxito');
  log(`monitor: status "${ar.status}", última execução ${ar.lastRun}`);

  // operador e alerta
  const op = { name: T.op, enabled: true, email: 'dba@exemplo.com', pager: '', pagerDays: 0 };
  await exec(A.addOperatorSql(op), 'msdb');
  await exec(A.updateOperatorSql(T.op, { ...op, email: 'novo@exemplo.com', pagerDays: 62, wdStart: 80000, wdEnd: 180000, saStart: 0, saEnd: 235959, suStart: 0, suEnd: 235959 }), 'msdb');
  assert.equal((await rows(`SELECT email_address AS e, pager_days AS d FROM msdb.dbo.sysoperators WHERE name = N'${T.op}'`, 'msdb'))[0].e, 'novo@exemplo.com');
  const al = { name: T.al, enabled: true, kind: 'severity', severity: 17, db: '', keyword: '', delay: 30, includeEmail: true, includePager: false, extra: '', jobName: T.job };
  await exec(A.addAlertSql(al), 'msdb');
  for (const q of A.notificationsDiff(T.al, [], [{ op: T.op, method: 1 }])) await exec(q, 'msdb');
  const [ar2] = await rows(`SELECT severity, delay_between_responses AS d, include_event_description AS i FROM msdb.dbo.sysalerts WHERE name = N'${T.al}'`, 'msdb');
  assert.deepEqual([ar2.severity, ar2.d, ar2.i], ['17', '30', '1']);
  assert.equal((await rows(`SELECT COUNT(*) AS c FROM msdb.dbo.sysnotifications`, 'msdb'))[0].c, '1');
  log('operador (add/update) e alerta com notificação');
  const props = await rows('EXEC msdb.dbo.sp_get_sqlagent_properties', 'msdb');
  assert.equal(props.length, 1);
  log(`propriedades do Agent: jobhistory_max_rows=${props[0].jobhistory_max_rows}`);

  await exec(`EXEC msdb.dbo.sp_purge_jobhistory @job_name = N'${T.job}'`, 'msdb');
  assert.equal((await rows(`SELECT COUNT(*) AS c FROM msdb.dbo.sysjobhistory`, 'msdb'))[0].c, '0');
  log('sp_purge_jobhistory por trabalho');
  console.log('E2E OK');
} finally {
  await cleanup();
  await post('/api/disconnect', { conn }).catch(() => {});
}
