// Testes das partes puras de ADMIN-SEC (T-SQL de segurança e do Agent). Rodar: node casStudio/ui/tests/run.mjs
import assert from 'node:assert/strict';
import * as S from '../js/admin/security-sql.js';
import * as A from '../js/admin/agent-sql.js';

const eq = assert.deepEqual;

// ----------------------------------------------------------------------------- logons
export function createLogin_opcoes_e_aspas() {
  const sql = S.createLoginSql({ name: 'o]k', password: "a'b#1", defaultDb: 'master', defaultLang: 'us_english', checkPolicy: true, checkExpiration: true, mustChange: true, credential: 'cr1' });
  assert.equal(sql, "CREATE LOGIN [o]]k] WITH PASSWORD = N'a''b#1' MUST_CHANGE, DEFAULT_DATABASE = [master], DEFAULT_LANGUAGE = [us_english], CHECK_EXPIRATION = ON, CHECK_POLICY = ON, CREDENTIAL = [cr1]");
  assert.equal(S.createLoginSql({ name: 'x', password: 'p', checkPolicy: false, checkExpiration: false }), "CREATE LOGIN [x] WITH PASSWORD = N'p', CHECK_EXPIRATION = OFF, CHECK_POLICY = OFF");
}
export function createLogin_windows() {
  assert.equal(S.createLoginSql({ windows: true, name: 'DOM\\ana', defaultDb: 'db1', password: 'ignorada' }), 'CREATE LOGIN [DOM\\ana] FROM WINDOWS WITH DEFAULT_DATABASE = [db1]');
  assert.equal(S.validateLogin({ windows: true, name: 'DOM\\ana' }, true), null);
  assert.ok(S.validateLogin({ windows: true, name: 'ana' }, true));
}
export function alterLogin_so_o_que_mudou() {
  const orig = { name: 'lg', disabled: false, defaultDb: 'master', defaultLang: 'us_english', checkPolicy: false, checkExpiration: false, credential: '' };
  eq(S.alterLoginSql(orig, { ...orig }), []);
  eq(S.alterLoginSql(orig, { ...orig, defaultDb: 'sec1' }), ['ALTER LOGIN [lg] WITH DEFAULT_DATABASE = [sec1]']);
  eq(S.alterLoginSql(orig, { ...orig, password: "n'p", oldPassword: 'velha', mustChange: true, checkPolicy: true, checkExpiration: true }),
    ["ALTER LOGIN [lg] WITH PASSWORD = N'n''p' OLD_PASSWORD = N'velha' MUST_CHANGE, CHECK_POLICY = ON, CHECK_EXPIRATION = ON"]);
  eq(S.alterLoginSql(orig, { ...orig, disabled: true }), ['ALTER LOGIN [lg] DISABLE']);
  eq(S.alterLoginSql({ ...orig, disabled: true }, { ...orig, disabled: false }), ['ALTER LOGIN [lg] ENABLE']);
  eq(S.alterLoginSql(orig, { ...orig, credential: 'c' }), ['ALTER LOGIN [lg] WITH CREDENTIAL = [c]']);
  eq(S.alterLoginSql({ ...orig, credential: 'c' }, orig), ['ALTER LOGIN [lg] WITH NO CREDENTIAL']);
}
export function alterLogin_ordem_politica_expiracao() {
  const on = { name: 'l', checkPolicy: true, checkExpiration: true };
  const off = { name: 'l', checkPolicy: false, checkExpiration: false };
  eq(S.alterLoginSql(on, off), ['ALTER LOGIN [l] WITH CHECK_EXPIRATION = OFF, CHECK_POLICY = OFF']);
  eq(S.alterLoginSql(off, on), ['ALTER LOGIN [l] WITH CHECK_POLICY = ON, CHECK_EXPIRATION = ON']);
}
export function validar_logon() {
  assert.match(S.validateLogin({ name: '' }, true), /nome/);
  assert.match(S.validateLogin({ name: 'a', password: '' }, true), /senha/i);
  assert.match(S.validateLogin({ name: 'a', password: 'x', confirm: 'y' }, true), /coincidem/);
  assert.equal(S.validateLogin({ name: 'a', password: '', confirm: '' }, false), null);
  assert.match(S.validateLogin({ name: 'a', password: 'x', confirm: 'x', mustChange: true, checkPolicy: false, checkExpiration: false }, true), /pol/i);
  assert.match(S.validateLogin({ name: 'a', password: '', mustChange: true, checkPolicy: true, checkExpiration: true }, false), /nova senha/);
  assert.equal(S.validateLogin({ name: 'a', password: 'x', confirm: 'x', checkPolicy: true, checkExpiration: false }, true), null);
}

// ----------------------------------------------------------------------------- funções e membros
export function diff_de_funcoes() {
  eq(S.memberDiff(['a', 'B'], ['b', 'c']), { add: ['c'], drop: ['a'] });
  eq(S.serverRolesSql('lg', ['dbcreator'], ['sysadmin']), ['ALTER SERVER ROLE [sysadmin] ADD MEMBER [lg]', 'ALTER SERVER ROLE [dbcreator] DROP MEMBER [lg]']);
  eq(S.dbRolesSql('u1', [], ['db_datareader', 'r]x']), ['ALTER ROLE [db_datareader] ADD MEMBER [u1]', 'ALTER ROLE [r]]x] ADD MEMBER [u1]']);
  eq(S.roleMembersSql('server', 'sr', ['a'], ['b']), ['ALTER SERVER ROLE [sr] ADD MEMBER [b]', 'ALTER SERVER ROLE [sr] DROP MEMBER [a]']);
  eq(S.roleMembersSql('db', 'r', [], ['u']), ['ALTER ROLE [r] ADD MEMBER [u]']);
  eq(S.serverRolesSql('lg', ['a'], ['a']), []);
}

// ----------------------------------------------------------------------------- permissões
export function grant_deny_revoke() {
  const t = { kind: 'object', schema: 's1', name: 't]1' };
  assert.equal(S.permSql({ action: 'GRANT', perm: 'SELECT', target: t, principal: 'u1', grantOption: true }), 'GRANT SELECT ON OBJECT::[s1].[t]]1] TO [u1] WITH GRANT OPTION');
  assert.equal(S.permSql({ action: 'DENY', perm: 'DELETE', target: t, principal: 'u1', cascade: true }), 'DENY DELETE ON OBJECT::[s1].[t]]1] TO [u1] CASCADE');
  assert.equal(S.permSql({ action: 'REVOKE', perm: 'SELECT', target: t, principal: 'u1', grantOption: true, cascade: true }), 'REVOKE GRANT OPTION FOR SELECT ON OBJECT::[s1].[t]]1] FROM [u1] CASCADE');
  assert.equal(S.permSql({ action: 'REVOKE', perm: 'SELECT', target: t, principal: 'u1' }), 'REVOKE SELECT ON OBJECT::[s1].[t]]1] FROM [u1]');
  assert.equal(S.permSql({ action: 'GRANT', perm: 'SELECT', target: t, cols: ['a', 'b'], principal: 'u' }), 'GRANT SELECT ([a], [b]) ON OBJECT::[s1].[t]]1] TO [u]');
  assert.equal(S.permSql({ action: 'GRANT', perm: 'ALTER ANY LOGIN', target: { kind: 'server' }, principal: 'l' }), 'GRANT ALTER ANY LOGIN TO [l]');
  assert.equal(S.permSql({ action: 'GRANT', perm: 'SELECT', target: { kind: 'schema', name: 's1' }, principal: 'u' }), 'GRANT SELECT ON SCHEMA::[s1] TO [u]');
}
export function diff_de_permissoes() {
  const t = { kind: 'object', schema: 'dbo', name: 'T' };
  eq(S.permDiffSql(t, 'u', { SELECT: 'G' }, { SELECT: 'G' }), []);
  eq(S.permDiffSql(t, 'u', {}, { SELECT: 'W', DELETE: 'D', INSERT: 'G' }), [
    'DENY DELETE ON OBJECT::[dbo].[T] TO [u]',
    'GRANT INSERT ON OBJECT::[dbo].[T] TO [u]',
    'GRANT SELECT ON OBJECT::[dbo].[T] TO [u] WITH GRANT OPTION',
  ]);
  eq(S.permDiffSql(t, 'u', { SELECT: 'W' }, { SELECT: 'G' }), ['REVOKE SELECT ON OBJECT::[dbo].[T] FROM [u] CASCADE', 'GRANT SELECT ON OBJECT::[dbo].[T] TO [u]']);
  eq(S.permDiffSql(t, 'u', { SELECT: 'W' }, {}), ['REVOKE SELECT ON OBJECT::[dbo].[T] FROM [u] CASCADE']);
  eq(S.permDiffSql(t, 'u', { SELECT: 'D' }, {}), ['REVOKE SELECT ON OBJECT::[dbo].[T] FROM [u]']);
  eq(S.permDiffSql(t, 'u', { SELECT: 'G' }, { SELECT: 'D' }), ['DENY SELECT ON OBJECT::[dbo].[T] TO [u]']);
  eq(S.permDiffSql(t, 'u', {}, { SELECT: 'G' }, ['c1']), ['GRANT SELECT ([c1]) ON OBJECT::[dbo].[T] TO [u]']);
}
export function mapa_de_permissoes() {
  eq(S.permMap([{ permission_name: 'select', state: 'W' }, { permission_name: 'DELETE', state: 'D' }, { permission_name: 'X', state: 'R' }]), { SELECT: 'W', DELETE: 'D' });
}
export function permissoes_por_tipo() {
  assert.ok(S.objectPermissionList('P').includes('EXECUTE') && !S.objectPermissionList('P').includes('SELECT'));
  assert.ok(S.objectPermissionList('U').includes('SELECT') && !S.objectPermissionList('U').includes('EXECUTE'));
  assert.equal(S.normObjType('SQL_STORED_PROCEDURE'), 'P');
  assert.equal(S.normObjType('USER_TABLE'), 'U');
  assert.equal(S.hasColumns('V'), true);
  assert.equal(S.hasColumns('P'), false);
}

// ----------------------------------------------------------------------------- mapeamento de usuário
export function mapeamento_por_banco() {
  const maps = [
    { db: 'a', mapped: true, origUser: '', user: 'lg', schema: 'dbo', roles: { orig: [], cur: ['db_datareader'] } },
    { db: 'b', mapped: false, origUser: 'u_b' },
    { db: 'c', mapped: true, origUser: 'old', origSchema: 'dbo', user: 'novo', schema: 's1', roles: { orig: ['db_owner'], cur: [] } },
    { db: 'd', mapped: false, origUser: '' },
    { db: 'e', mapped: true, origUser: 'x', origSchema: 'dbo', user: 'x', schema: 'dbo', roles: { orig: ['r'], cur: ['r'] } },
  ];
  eq(S.mappingPlan('lg', maps), [
    { db: 'a', sql: 'CREATE USER [lg] FOR LOGIN [lg] WITH DEFAULT_SCHEMA = [dbo]' },
    { db: 'a', sql: 'ALTER ROLE [db_datareader] ADD MEMBER [lg]' },
    { db: 'b', sql: 'DROP USER [u_b]' },
    { db: 'c', sql: 'ALTER USER [old] WITH NAME = [novo]' },
    { db: 'c', sql: 'ALTER USER [novo] WITH DEFAULT_SCHEMA = [s1]' },
    { db: 'c', sql: 'ALTER ROLE [db_owner] DROP MEMBER [novo]' },
  ]);
}
export function script_de_plano() {
  const txt = S.planScript([S.step(null, 'A'), S.step('d1', 'B'), S.step('d1', 'C'), S.step('d2', 'D')]);
  assert.equal(txt, 'A\nGO\nUSE [d1]\nGO\nB\nGO\nC\nGO\nUSE [d2]\nGO\nD\nGO\n');
  assert.equal(S.planScript([]), '');
}

// ----------------------------------------------------------------------------- credencial, usuário, esquema, ext
export function credencial() {
  assert.equal(S.credentialSql(null, { name: 'c', identity: "i'd", secret: 's' }), "CREATE CREDENTIAL [c] WITH IDENTITY = N'i''d', SECRET = N's'");
  assert.equal(S.credentialSql({ name: 'c', identity: 'a' }, { name: 'c', identity: 'a', secret: '' }), null);
  assert.equal(S.credentialSql({ name: 'c', identity: 'a' }, { name: 'c', identity: 'b', secret: 'x' }), "ALTER CREDENTIAL [c] WITH IDENTITY = N'b', SECRET = N'x'");
}
export function usuario() {
  assert.equal(S.createUserSql({ type: 'login', name: 'u', login: 'l', schema: 'dbo' }), 'CREATE USER [u] FOR LOGIN [l] WITH DEFAULT_SCHEMA = [dbo]');
  assert.equal(S.createUserSql({ type: 'nologin', name: 'u' }), 'CREATE USER [u] WITHOUT LOGIN');
  assert.equal(S.createUserSql({ type: 'password', name: 'u', password: "p'", schema: 's' }), "CREATE USER [u] WITH PASSWORD = N'p''', DEFAULT_SCHEMA = [s]");
  eq(S.alterUserSql({ name: 'u', schema: 'dbo', login: 'l' }, { name: 'v', schema: 's1', login: 'l' }), { statements: ['ALTER USER [u] WITH NAME = [v]', 'ALTER USER [v] WITH DEFAULT_SCHEMA = [s1]'], name: 'v' });
  eq(S.alterUserSql({ name: 'u', schema: 'dbo', login: 'l' }, { name: 'u', schema: 'dbo', login: 'l' }), { statements: [], name: 'u' });
}
export function funcao_esquema() {
  assert.equal(S.createRoleSql('r', 'dbo'), 'CREATE ROLE [r] AUTHORIZATION [dbo]');
  assert.equal(S.createRoleSql('r', ''), 'CREATE ROLE [r]');
  assert.equal(S.createSchemaSql('s', 'u'), 'CREATE SCHEMA [s] AUTHORIZATION [u]');
  assert.equal(S.authorizeSql('schema', 's', 'u'), 'ALTER AUTHORIZATION ON SCHEMA::[s] TO [u]');
}
export function propriedades_estendidas() {
  const lv = [['SCHEMA', 's1']];
  eq(S.extPropsSql(lv, [{ name: 'a', value: '1' }, { name: 'b', value: '2' }], [{ name: 'a', value: '9' }, { name: 'c', value: "x'y" }]), [
    "EXEC sys.sp_updateextendedproperty @name = N'a', @value = N'9', @level0type = N'SCHEMA', @level0name = N's1'",
    "EXEC sys.sp_addextendedproperty @name = N'c', @value = N'x''y', @level0type = N'SCHEMA', @level0name = N's1'",
    "EXEC sys.sp_dropextendedproperty @name = N'b', @level0type = N'SCHEMA', @level0name = N's1'",
  ]);
  eq(S.extPropsSql(lv, [{ name: 'a', value: '1' }], [{ name: 'a', value: '1' }]), []);
}

// ----------------------------------------------------------------------------- agent: datas, horas, durações
export function formatacao_msdb() {
  assert.equal(A.fmtRunDate(20261201), '01/12/2026');
  assert.equal(A.fmtRunDate(0), '');
  assert.equal(A.fmtRunTime(183757), '18:37:57');
  assert.equal(A.fmtRunTime(0), '00:00:00');
  assert.equal(A.fmtRunTime(5), '00:00:05');
  assert.equal(A.fmtDuration(10203), '01:02:03');
  assert.equal(A.fmtDuration(7), '00:00:07');
  assert.equal(A.durationSeconds(10203), 3723);
  assert.equal(A.fmtDateTime(20261201, 91500), '01/12/2026 09:15:00');
  assert.equal(A.fmtDateTime(0, 0), '');
  const d = A.runDateTime(20261201, 183757);
  assert.equal(d.getFullYear() * 10000 + (d.getMonth() + 1) * 100 + d.getDate(), 20261201);
  assert.equal(d.getHours() * 10000 + d.getMinutes() * 100 + d.getSeconds(), 183757);
  assert.equal(A.runDateTime(0, 0), null);
  assert.equal(A.dateToInt('2026-12-01'), 20261201);
  assert.equal(A.intToDate(20261201), '2026-12-01');
  assert.equal(A.timeToInt('18:30:05'), 183005);
  assert.equal(A.timeToInt('7:05'), 70500);
  assert.equal(A.intToTime(183005), '18:30:05');
  assert.equal(A.runStatusText(1), 'Êxito');
  assert.equal(A.runStatusText(0), 'Falha');
}

// ----------------------------------------------------------------------------- agent: agendas
const base = () => A.defaultSchedule(20261201);
export function agenda_diaria_a_cada_15_minutos() {
  const f = { ...base(), name: 's', daily: 'repeat', subUnit: 'minute', subEvery: 15, from: '00:00:00', to: '23:59:59' };
  eq(A.scheduleToFreq(f), { freq_type: 4, freq_interval: 1, freq_subday_type: 4, freq_subday_interval: 15, freq_relative_interval: 0, freq_recurrence_factor: 0, active_start_date: 20261201, active_end_date: 99991231, active_start_time: 0, active_end_time: 235959 });
  assert.equal(A.scheduleSummary(f), 'Ocorre todos os dias a cada 15 minutos entre 00:00:00 e 23:59:59. A agenda será usada a partir de 01/12/2026.');
}
export function agenda_uma_vez_por_dia() {
  const f = { ...base(), name: 's', at: '03:30:00', every: 2 };
  const c = A.scheduleToFreq(f);
  assert.equal(c.freq_type, 4); assert.equal(c.freq_interval, 2); assert.equal(c.freq_subday_type, 1); assert.equal(c.active_start_time, 33000);
  assert.equal(A.scheduleSummary(f), 'Ocorre a cada 2 dias às 03:30:00. A agenda será usada a partir de 01/12/2026.');
}
export function agenda_semanal() {
  const f = { ...base(), name: 's', freq: 'weekly', weekDays: 2 | 4 | 32, every: 1, at: '08:00:00' };
  const c = A.scheduleToFreq(f);
  assert.equal(c.freq_type, 8); assert.equal(c.freq_interval, 38); assert.equal(c.freq_recurrence_factor, 1);
  assert.equal(A.scheduleSummary(f), 'Ocorre a cada semana em segunda-feira, terça-feira e sexta-feira às 08:00:00. A agenda será usada a partir de 01/12/2026.');
  assert.equal(A.scheduleSummary({ ...f, every: 2, weekDays: 64 }), 'Ocorre a cada 2 semanas em sábado às 08:00:00. A agenda será usada a partir de 01/12/2026.');
}
export function agenda_mensal() {
  const dia = { ...base(), name: 's', freq: 'monthly', monthMode: 'day', monthDay: 15, monthEvery: 3, at: '01:00:00' };
  const c = A.scheduleToFreq(dia);
  assert.equal(c.freq_type, 16); assert.equal(c.freq_interval, 15); assert.equal(c.freq_recurrence_factor, 3);
  assert.equal(A.scheduleSummary(dia), 'Ocorre no dia 15 de a cada 3 meses às 01:00:00. A agenda será usada a partir de 01/12/2026.'.replace('de a cada', 'de a cada'));
  const rel = { ...base(), name: 's', freq: 'monthly', monthMode: 'rel', relInterval: 16, relDay: 5, monthEvery: 1, at: '22:00:00' };
  const r = A.scheduleToFreq(rel);
  assert.equal(r.freq_type, 32); assert.equal(r.freq_interval, 5); assert.equal(r.freq_relative_interval, 16);
  assert.match(A.scheduleSummary(rel), /^Ocorre no\(a\) último\(a\) quinta-feira de todo mês às 22:00:00\./);
}
export function agenda_uma_vez_e_inicio_do_agent() {
  const once = { ...base(), kind: 'once', onceDate: 20270105, onceTime: '10:00:00' };
  const c = A.scheduleToFreq(once);
  assert.equal(c.freq_type, 1); assert.equal(c.active_start_date, 20270105); assert.equal(c.active_start_time, 100000);
  assert.equal(A.scheduleSummary(once), 'Ocorre uma vez em 05/01/2027 às 10:00:00.');
  assert.equal(A.scheduleToFreq({ ...base(), kind: 'startup' }).freq_type, 64);
  assert.equal(A.scheduleToFreq({ ...base(), kind: 'idle' }).freq_type, 128);
  assert.match(A.scheduleSummary({ ...base(), kind: 'startup' }), /Agent iniciar/);
}
export function agenda_ida_e_volta() {
  const casos = [
    { ...base(), name: 'a', daily: 'repeat', subUnit: 'hour', subEvery: 4, from: '06:00:00', to: '18:00:00', every: 3 },
    { ...base(), name: 'b', freq: 'weekly', weekDays: 1 | 64, every: 2, at: '23:15:00', noEnd: false, endDate: 20271231 },
    { ...base(), name: 'c', freq: 'monthly', monthMode: 'day', monthDay: 31, monthEvery: 2, at: '00:00:30' },
    { ...base(), name: 'd', freq: 'monthly', monthMode: 'rel', relInterval: 2, relDay: 8, monthEvery: 6, daily: 'repeat', subUnit: 'second', subEvery: 30, from: '01:00:00', to: '02:00:00' },
    { ...base(), name: 'e', kind: 'once', onceDate: 20270301, onceTime: '04:05:06' },
    { ...base(), name: 'f', kind: 'startup' },
  ];
  for (const f of casos) {
    const c = A.scheduleToFreq(f);
    const back = A.freqToSchedule(c, f.name, true);
    eq(A.scheduleToFreq(back), c, `freq ida e volta: ${f.name}`);
    assert.equal(A.scheduleSummary(back), A.scheduleSummary(f), `resumo ida e volta: ${f.name}`);
  }
}
export function agenda_validacao_e_sql() {
  assert.match(A.validateSchedule({ ...base(), name: '' }), /nome/);
  assert.match(A.validateSchedule({ ...base(), name: 'x', freq: 'weekly', weekDays: 0 }), /dia da semana/);
  assert.match(A.validateSchedule({ ...base(), name: 'x', daily: 'repeat', from: '10:00:00', to: '09:00:00' }), /horário final/);
  assert.equal(A.validateSchedule({ ...base(), name: 'x' }), null);
  const sql = A.addScheduleSql({ ...base(), name: "s'1", daily: 'repeat', subUnit: 'minute', subEvery: 15 });
  assert.match(sql, /^EXEC msdb\.dbo\.sp_add_schedule @schedule_name = N's''1', @enabled = 1, @freq_type = 4, @freq_interval = 1, @freq_subday_type = 4, @freq_subday_interval = 15,/);
  assert.match(A.updateScheduleSql(7, { ...base(), name: 'n' }), /^EXEC msdb\.dbo\.sp_update_schedule @schedule_id = 7, @new_name = N'n', @enabled = 1,/);
}

// ----------------------------------------------------------------------------- agent: etapas
const st = (key, name, extra = {}) => ({ _key: key, name, db: 'master', command: 'SELECT 1', runAs: '', onSuccess: 3, onSuccessKey: '', onFail: 2, onFailKey: '', retries: 0, retryInterval: 0, outputFile: '', appendFile: false, logTable: false, appendTable: false, includeInHistory: false, ...extra });
export function etapas_mover_e_destinos_por_chave() {
  const a = st('a', 'A', { onSuccess: 4, onSuccessKey: 'c' }), b = st('b', 'B'), c = st('c', 'C');
  const m = A.moveStep([a, b, c], 2, -1);
  eq(m.map((s) => s._key), ['a', 'c', 'b']);
  assert.equal(A.actionText(4, 'c', m), 'Ir para a etapa 2: C');
  eq(A.moveStep([a, b, c], 0, -1).map((s) => s._key), ['a', 'b', 'c']);
  eq(A.moveStep([a, b, c], 2, 1).map((s) => s._key), ['a', 'b', 'c']);
}
export function etapas_excluir_redireciona() {
  const a = st('a', 'A', { onSuccess: 4, onSuccessKey: 'b', onFail: 4, onFailKey: 'b' }), b = st('b', 'B'), c = st('c', 'C');
  const r = A.removeStep([a, b, c], 1);
  eq(r.map((s) => s._key), ['a', 'c']);
  assert.equal(r[0].onSuccess, 1);
  assert.equal(r[0].onFail, 2);
  const ins = A.insertStep([a, c], 1, st('n', 'N'));
  eq(ins.map((s) => s._key), ['a', 'n', 'c']);
}
export function etapas_validacao() {
  const l = [st('a', 'A')];
  assert.match(A.validateStep(st('x', ''), l, 'x'), /nome/);
  assert.match(A.validateStep(st('x', 'a'), l, 'x'), /Já existe/);
  assert.equal(A.validateStep(st('a', 'A'), l, 'a'), null);
  assert.match(A.validateStep(st('x', 'X', { command: '  ' }), l, 'x'), /comando/);
  assert.match(A.validateStep(st('x', 'X', { onSuccess: 4, onSuccessKey: 'zz' }), l, 'x'), /destino/);
}
export function etapas_plano_de_sql() {
  const J = "N'guid'";
  const a = st('a', 'A'), b = st('b', 'B'), c = st('c', 'C');
  eq(A.stepsPlanSql(J, [a, b], [a, b]), []);
  // nova no fim
  let p = A.stepsPlanSql(J, [a], [a, b]);
  assert.equal(p.length, 1); assert.match(p[0], /^EXEC msdb\.dbo\.sp_add_jobstep @job_id = N'guid', @step_id = 2, @step_name = N'B', @subsystem = N'TSQL', @command = N'SELECT 1'/);
  // exclusão da primeira → delete id 1, sem update
  p = A.stepsPlanSql(J, [a, b], [b]);
  eq(p, ["EXEC msdb.dbo.sp_delete_jobstep @job_id = N'guid', @step_id = 1"]);
  // alteração de comando
  p = A.stepsPlanSql(J, [a, b], [a, { ...b, command: "SELECT 'x'" }]);
  assert.equal(p.length, 1); assert.match(p[0], /^EXEC msdb\.dbo\.sp_update_jobstep @job_id = N'guid', @step_id = 2, .*@command = N'SELECT ''x'''/);
  // exclusões saem de trás para frente
  p = A.stepsPlanSql(J, [a, b, c], [b]);
  eq(p, ["EXEC msdb.dbo.sp_delete_jobstep @job_id = N'guid', @step_id = 3", "EXEC msdb.dbo.sp_delete_jobstep @job_id = N'guid', @step_id = 1"]);
  // reordenação: apaga tudo e recria na ordem nova
  p = A.stepsPlanSql(J, [a, b], [b, a]);
  assert.equal(p[0], "EXEC msdb.dbo.sp_delete_jobstep @job_id = N'guid', @step_id = 0");
  assert.equal(p.length, 3); assert.match(p[1], /@step_id = 1, @step_name = N'B'/); assert.match(p[2], /@step_id = 2, @step_name = N'A'/);
  // destino "ir para a etapa" resolvido pela posição final
  const x = st('x', 'X', { onSuccess: 4, onSuccessKey: 'b' });
  p = A.stepsPlanSql(J, [], [x, b]);
  assert.match(p[0], /@on_success_action = 4, @on_success_step_id = 2,/);
  const args = A.stepArgs(st('q', 'Q', { retries: 2, retryInterval: 5, outputFile: 'C:\\o.txt', appendFile: true, includeInHistory: true, runAs: 'u' }), []);
  assert.ok(args.includes('@retry_attempts = 2') && args.includes('@retry_interval = 5') && args.includes("@output_file_name = N'C:\\o.txt'") && args.includes('@flags = 6') && args.includes("@database_user_name = N'u'"));
}

// ----------------------------------------------------------------------------- agent: operador e alerta
export function operador_e_alerta() {
  assert.equal(A.pagerDayMask([true, false, true, false, false, false, true]), 1 | 4 | 64);
  eq(A.pagerDays(5), [true, false, true, false, false, false, false]);
  const o = { name: "o'p", enabled: true, email: 'a@b.c', pager: '', pagerDays: 0 };
  assert.equal(A.addOperatorSql(o), "EXEC msdb.dbo.sp_add_operator @name = N'o''p', @enabled = 1, @email_address = N'a@b.c', @pager_address = N'', @pager_days = 0");
  assert.match(A.updateOperatorSql('x', { ...o, name: 'y' }), /^EXEC msdb\.dbo\.sp_update_operator @name = N'x', @new_name = N'y', /);
  assert.match(A.addOperatorSql({ ...o, pagerDays: 62, wdStart: 80000, wdEnd: 180000, saStart: 0, saEnd: 235959, suStart: 0, suEnd: 235959 }), /@weekday_pager_start_time = 80000/);
  const a = { name: 'al', enabled: true, kind: 'severity', severity: 17, db: 'sec1', keyword: 'x', delay: 60, includeEmail: true, includePager: false, extra: '', jobName: 'J1' };
  assert.equal(A.addAlertSql(a), "EXEC msdb.dbo.sp_add_alert @name = N'al', @enabled = 1, @delay_between_responses = 60, @severity = 17, @message_id = 0, @database_name = N'sec1', @event_description_keyword = N'x', @include_event_description_in = 1, @job_name = N'J1'");
  assert.match(A.addAlertSql({ ...a, kind: 'message', messageId: 50001 }), /@message_id = 50001, @severity = 0/);
  eq(A.notificationsDiff('al', [{ op: 'a', method: 1 }, { op: 'b', method: 1 }], [{ op: 'a', method: 3 }, { op: 'c', method: 2 }]), [
    "EXEC msdb.dbo.sp_update_notification @alert_name = N'al', @operator_name = N'a', @notification_method = 3",
    "EXEC msdb.dbo.sp_add_notification @alert_name = N'al', @operator_name = N'c', @notification_method = 2",
    "EXEC msdb.dbo.sp_delete_notification @alert_name = N'al', @operator_name = N'b'",
  ]);
}

// ----------------------------------------------------------------------------- agent: histórico e monitor
const hrow = (id, job, step, status, date, time, extra = {}) => ({ instance_id: String(id), job_id: job, job_name: job === 'A' ? 'Backup' : 'Limpeza', step_id: String(step), step_name: step ? `e${step}` : '(Job outcome)', message: `m${id}`, run_status: String(status), run_date: String(date), run_time: String(time), run_duration: '0', retries_attempted: '0', server: '(local)', ...extra });
export function historico_agrupa_execucoes() {
  const rows = [
    hrow(1, 'A', 1, 1, 20261201, 80000), hrow(2, 'A', 2, 0, 20261201, 80001), hrow(3, 'A', 0, 0, 20261201, 80000),
    hrow(4, 'B', 1, 1, 20261201, 90000), hrow(5, 'B', 0, 1, 20261201, 90000),
    hrow(6, 'A', 1, 1, 20261202, 80000), hrow(7, 'A', 0, 1, 20261202, 80000),
    hrow(8, 'B', 1, 1, 20261203, 70000), // execução sem resultado ainda
  ];
  const runs = A.groupRuns(rows);
  eq(runs.map((r) => [r.jobId, r.steps.length, r.outcome ? r.outcome.run_status : null]), [['B', 1, null], ['A', 1, '1'], ['B', 1, '1'], ['A', 2, '0']]);
  assert.equal(A.filterRuns(runs, { result: 'fail' }).length, 1);
  assert.equal(A.filterRuns(runs, { result: 'ok' }).length, 2);
  assert.equal(A.filterRuns(runs, { name: 'limp' }).length, 2);
  assert.equal(A.filterRuns(runs, { from: '2026-12-02', to: '2026-12-02' }).length, 1);
  assert.equal(A.filterRuns(runs, { from: '2026-12-04' }).length, 0);
  const csv = A.historyCsv(runs.slice(1, 2));
  assert.ok(csv.startsWith('\ufeff"Data";"ID da Etapa"'));
  assert.match(csv, /"02\/12\/2026 08:00:00";"0";"\(local\)";"Backup";"\(Job outcome\)";"Êxito";"m7"/);
  assert.equal(A.historyCsv([]).split('\r\n').length, 1);
}
export function monitor_linha_de_atividade() {
  const r = { name: 'J', enabled: '1', current_execution_status: '4', last_run_date: '20261201', last_run_time: '183757', last_run_outcome: '1', next_run_date: '20261202', next_run_time: '0', category: 'Database Maintenance', has_step: '1', has_schedule: '0' };
  eq(A.activityRow(r, new Map([['Database Maintenance', 3]])), { name: 'J', enabled: true, status: 'Ocioso', running: false, lastOutcome: 'Êxito', lastRun: '01/12/2026 18:37:57', nextRun: '02/12/2026 00:00:00', category: 'Database Maintenance', executable: true, scheduled: false, categoryId: 3 });
  const sem = A.activityRow({ ...r, last_run_date: '0', next_run_date: '0', current_execution_status: '1' });
  assert.equal(sem.lastOutcome, 'Desconhecido'); assert.equal(sem.nextRun, ''); assert.equal(sem.running, true); assert.equal(sem.status, 'Em execução');
}
export function plano_de_trabalho_novo_e_editado() {
  const mk = (n, extra = {}) => ({ _key: n, name: n, db: 'master', command: 'SELECT 1', runAs: '', onSuccess: 3, onSuccessKey: '', onFail: 2, onFailKey: '', retries: 0, retryInterval: 0, outputFile: '', appendFile: false, logTable: false, appendTable: false, includeInHistory: false, ...extra });
  const sch = { ...A.defaultSchedule(20261201), name: 'sch' };
  const job = { ...A.emptyJob(), name: "J'1", owner: 'sa', steps: [mk('a')], startKey: 'a', schedules: [{ id: 0, name: 'sch', form: sch, dirty: true }], local: true };
  const [novo, ...extra] = A.jobPlanBatches(null, null, job);
  assert.equal(extra.length, 0);
  assert.match(novo, /^DECLARE @job_id uniqueidentifier, @sid int\nEXEC msdb\.dbo\.sp_add_job @job_name = N'J''1', @enabled = 1, @description = N'', @category_name = N'\[Uncategorized \(Local\)\]', @owner_login_name = N'sa', .*@job_id = @job_id OUTPUT\n/);
  assert.match(novo, /sp_add_jobstep @job_id = @job_id, @step_id = 1, @step_name = N'a'/);
  assert.match(novo, /sp_add_schedule @schedule_name = N'sch', @enabled = 1, @freq_type = 4,.*@schedule_id = @sid OUTPUT\nEXEC msdb\.dbo\.sp_attach_schedule @job_id = @job_id, @schedule_id = @sid/);
  assert.match(novo, /sp_add_jobserver @job_id = @job_id, @server_name = N'\(local\)'$/);
  // edição sem mudanças → nada
  const orig = JSON.parse(JSON.stringify({ ...job, schedules: [{ id: 5, name: 'sch', form: sch, dirty: false }] }));
  eq(A.jobPlanBatches('GUID', orig, JSON.parse(JSON.stringify(orig))), []);
  // edição: renomear, desabilitar, trocar agenda por outra existente, destino
  const cur = JSON.parse(JSON.stringify(orig));
  cur.name = 'Novo'; cur.enabled = false; cur.schedules = [{ id: 9, name: 'outra', form: sch, dirty: false }]; cur.local = false;
  eq(A.jobPlanBatches('GUID', orig, cur), [
    "EXEC msdb.dbo.sp_update_job @job_id = N'GUID', @new_name = N'Novo', @enabled = 0",
    "EXEC msdb.dbo.sp_detach_schedule @job_id = N'GUID', @schedule_id = 5, @delete_unused_schedule = 1",
    "EXEC msdb.dbo.sp_attach_schedule @job_id = N'GUID', @schedule_id = 9",
    "EXEC msdb.dbo.sp_delete_jobserver @job_id = N'GUID', @server_name = N'(local)'",
  ]);
  // agenda existente editada → sp_update_schedule
  const ed = JSON.parse(JSON.stringify(orig)); ed.schedules[0].form.name = 'sch2'; ed.schedules[0].dirty = true;
  assert.match(A.jobPlanBatches('GUID', orig, ed)[0], /^EXEC msdb\.dbo\.sp_update_schedule @schedule_id = 5, @new_name = N'sch2'/);
  // notificações
  const n = JSON.parse(JSON.stringify(orig)); n.email = { level: 2, op: 'dba' };
  assert.match(A.jobPlanBatches('GUID', orig, n)[0], /@notify_level_email = 2, @notify_email_operator_name = N'dba'/);
}
