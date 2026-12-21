// Segurança: logons, funções de servidor, credenciais, usuários, funções de banco, esquemas, permissões de objeto.
// T-SQL gerado em security-sql.js (puro, testado em Node). Aqui ficam os diálogos.
import { studio } from '../studio.js';
import { qn, qs, q2 } from '../sql.js';
import { confirmBox, showError, toast } from '../ui.js';
import {
  h, icon, clear, field, input, checkbox, select, simpleTable,
  rowsOf, num, str, adminDialog, selectDialog, pickerField, permissionGrid, extPropsGrid, checkList,
} from './security-ui.js';
import * as S from './security-sql.js';
import { userProperties } from './security-db.js';
import { databaseRoleProperties, schemaProperties, objectPermissions } from './security-obj.js';

export * from './security-sql.js';
export { userProperties, databaseRoleProperties, schemaProperties, objectPermissions };

const pwd = (attrs = {}) => h('input', { class: 'inp', type: 'password', autocomplete: 'new-password', ...attrs });

// Listas reutilizadas -------------------------------------------------------------------------
export const listLogins = (s) => rowsOf(s, "SELECT name, type FROM sys.server_principals WHERE type IN ('S','U','G') ORDER BY name")
  .then((r) => r.map((x) => ({ name: x.name, icon: 'login', kind: 'Logon' })));
export const listServerRoles = (s) => rowsOf(s, "SELECT name, is_fixed_role FROM sys.server_principals WHERE type = 'R' ORDER BY name")
  .then((r) => r.map((x) => ({ name: x.name, fixed: num(x.is_fixed_role) === 1 || x.name === 'public' })));
export const listDatabases = (s) => rowsOf(s, "SELECT name FROM sys.databases WHERE state_desc = 'ONLINE' ORDER BY name").then((r) => r.map((x) => x.name));

// ---------------------------------------------------------------------------------------------
// Logon
// ---------------------------------------------------------------------------------------------
async function loadLogin(s, name) {
  const [p] = await rowsOf(s, `SELECT p.name, p.principal_id, p.is_disabled, p.default_database_name, p.default_language_name, p.credential_id,
    p.type, l.is_policy_checked, l.is_expiration_checked, p.create_date, p.modify_date
    FROM sys.server_principals p LEFT JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.name = ${qs(name)}`);
  if (!p) throw new Error(`O logon '${name}' não existe.`);
  const [cred, roles, perms, locked] = await Promise.all([
    p.credential_id == null ? [] : rowsOf(s, `SELECT name FROM sys.credentials WHERE credential_id = ${num(p.credential_id)}`),
    rowsOf(s, `SELECT r.name FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id
      WHERE m.member_principal_id = ${num(p.principal_id)}`),
    rowsOf(s, `SELECT permission_name, state, grantor_principal_id FROM sys.server_permissions WHERE class = 100 AND grantee_principal_id = ${num(p.principal_id)}`),
    rowsOf(s, `SELECT CAST(LOGINPROPERTY(${qs(name)}, 'IsLocked') AS int) AS v`).catch(() => []),
  ]);
  return {
    name: p.name, id: num(p.principal_id), windows: p.type === 'U', disabled: num(p.is_disabled) === 1, defaultDb: str(p.default_database_name), defaultLang: str(p.default_language_name),
    checkPolicy: num(p.is_policy_checked) === 1, checkExpiration: num(p.is_expiration_checked) === 1, credential: cred[0]?.name || '',
    roles: roles.map((r) => r.name), perms, locked: num(locked[0]?.v) === 1, created: p.create_date, modified: p.modify_date,
  };
}

/** Bancos online com o usuário mapeado a este logon (por SID) e as funções dele. */
async function loadMappings(s, name, dbs) {
  const maps = [];
  for (const db of dbs) {
    try {
      const [u] = await rowsOf(s, `SELECT u.name, u.default_schema_name, u.principal_id FROM ${qn(db)}.sys.database_principals u
        WHERE u.type IN ('S','U') AND u.sid = (SELECT sid FROM sys.server_principals WHERE name = ${qs(name)})`);
      maps.push({ db, origUser: u?.name || '', origSchema: u ? str(u.default_schema_name) : '', mapped: !!u, user: u?.name || '', schema: u ? str(u.default_schema_name) : '', userId: u ? num(u.principal_id) : 0, roles: null });
    } catch (e) {
      maps.push({ db, origUser: '', origSchema: '', mapped: false, user: '', schema: '', userId: 0, roles: null, error: e.message });
    }
  }
  return maps;
}

async function dbRoleInfo(s, db, userId) {
  const roles = await rowsOf(s, `SELECT name, is_fixed_role FROM ${qn(db)}.sys.database_principals WHERE type = 'R' ORDER BY is_fixed_role DESC, name`);
  const mem = userId ? await rowsOf(s, `SELECT r.name FROM ${qn(db)}.sys.database_role_members m JOIN ${qn(db)}.sys.database_principals r ON r.principal_id = m.role_principal_id WHERE m.member_principal_id = ${userId}`) : [];
  return { roles: roles.map((r) => r.name).filter((n) => n !== 'public'), member: mem.map((r) => r.name).filter((n) => n !== 'public') };
}

export async function loginProperties(s, name = null) {
  const isNew = !name;
  let orig = { name: '', disabled: false, defaultDb: 'master', defaultLang: 'us_english', checkPolicy: true, checkExpiration: false, credential: '', roles: [], perms: [], locked: false };
  let dbs = [], allRoles = [], creds = [], langs = [], grantorNames = new Map();
  try {
    if (!isNew) orig = await loadLogin(s, name);
    [dbs, allRoles, creds, langs] = await Promise.all([
      listDatabases(s), listServerRoles(s),
      rowsOf(s, 'SELECT name FROM sys.credentials ORDER BY name').catch(() => []),
      rowsOf(s, 'SELECT name FROM sys.syslanguages ORDER BY name').catch(() => []),
    ]);
    const gp = await rowsOf(s, 'SELECT principal_id, name FROM sys.server_principals');
    grantorNames = new Map(gp.map((x) => [num(x.principal_id), x.name]));
  } catch (e) { return showError(e); }

  const f = {
    name: input(orig.name, { disabled: !isNew }),
    password: pwd(), confirm: pwd(), oldPassword: pwd(),
    useOld: checkbox('Especificar senha antiga', false),
    policy: checkbox('Impor política de senha', orig.checkPolicy),
    expiration: checkbox('Impor expiração de senha', orig.checkExpiration),
    mustChange: checkbox('O usuário deve alterar a senha no próximo logon', false),
    defDb: select(dbs, orig.defaultDb || 'master'),
    defLang: select(langs.length ? langs.map((x) => x.name) : ['us_english'], orig.defaultLang || 'us_english'),
    useCred: checkbox('Mapeado para credencial', !!orig.credential),
    cred: select(['', ...creds.map((c) => c.name)], orig.credential),
    unlock: checkbox('O logon está bloqueado (marque para desbloquear)', false),
    kind: select([['sql', 'Autenticação do SQL Server'], ['windows', 'Autenticação do Windows']], 'sql', { 'aria-label': 'Tipo de autenticação' }),
  };
  const sqlBox = h('div', { class: 'asec-sub' });
  f.kind.onchange = () => { sqlBox.hidden = f.kind.value === 'windows'; };
  f.oldPassword.disabled = true;
  f.useOld.input.onchange = () => { f.oldPassword.disabled = !f.useOld.checked; if (!f.useOld.checked) f.oldPassword.value = ''; };
  f.mustChange.input.onchange = () => { if (f.mustChange.checked) { f.policy.checked = true; f.expiration.checked = true; } };
  f.expiration.input.onchange = () => { if (f.expiration.checked) f.policy.checked = true; };
  f.policy.input.onchange = () => { if (!f.policy.checked) { f.expiration.checked = false; f.mustChange.checked = false; } };
  f.useCred.input.onchange = () => { f.cred.disabled = !f.useCred.checked; if (!f.useCred.checked) f.cred.value = ''; };
  f.cred.disabled = !f.useCred.checked;
  f.unlock.input.disabled = !orig.locked;
  f.unlock.input.checked = false;

  const state = { roles: null, maps: null, grid: null, status: { connectDeny: false, disabled: orig.disabled }, mapRoles: new Map() };
  const permRows = orig.perms.filter((p) => p.permission_name !== 'CONNECT SQL');
  const connectRow = orig.perms.find((p) => p.permission_name === 'CONNECT SQL');
  state.status.connectDeny = connectRow?.state === 'D';
  const origConnectDeny = state.status.connectDeny;
  const permOrig = S.permMap(orig.perms.filter((p) => p.permission_name !== 'CONNECT SQL'));
  const permGrantors = Object.fromEntries(permRows.map((p) => [String(p.permission_name).toUpperCase(), grantorNames.get(num(p.grantor_principal_id)) || '']));

  const pages = [
    {
      title: 'Geral', icon: 'login', render: (c) => {
        c.append(
          h('div', { class: 'asec-form' },
            field('Nome de logon:', f.name),
            isNew ? field('Autenticação:', f.kind)
              : h('div', { class: 'asec-note' }, orig.windows ? 'Autenticação do Windows. Senha e política são administradas pelo sistema operacional.' : 'Autenticação do SQL Server'),
            !orig.windows ? (sqlBox.append(
              field('Senha:', f.password), field('Confirmar senha:', f.confirm),
              ...(!isNew ? [h('div', { class: 'asec-inline2' }, f.useOld, field('Senha antiga:', f.oldPassword))] : []),
              f.policy, f.expiration, f.mustChange, ...(!isNew ? [f.unlock] : [])), sqlBox) : null,
            h('div', { class: 'asec-sub' }, f.useCred, field('Credencial:', f.cred)),
            field('Banco de dados padrão:', f.defDb), field('Idioma padrão:', f.defLang),
            !isNew && !orig.windows && f.password.value === '' ? h('div', { class: 'asec-note' }, 'Deixe a senha em branco para mantê-la.') : null));
      },
    },
    {
      title: 'Funções de Servidor', icon: 'role', render: (c) => {
        const items = allRoles.filter((r) => r.name !== 'public').map((r) => ({ name: r.name, note: r.fixed ? '' : '(personalizada)' }));
        state.roles = checkList(items, orig.roles.filter((r) => r !== 'public'), { empty: 'Nenhuma função de servidor.' });
        c.append(h('div', { class: 'asec-note' }, 'Funções de servidor são usadas para conceder privilégios de servidor a este logon:'), state.roles.el);
      },
    },
    {
      title: 'Mapeamento de Usuário', icon: 'user', render: (c) => (state.mapsP = (async () => {
        const host = h('div', { class: 'asec-note' }, 'Carregando mapeamentos...');
        c.append(host);
        if (isNew) state.maps = dbs.map((db) => ({ db, origUser: '', origSchema: '', mapped: false, user: '', schema: '', userId: 0 }));
        else state.maps = await loadMappings(s, orig.name, dbs);
        const rolePane = h('div', { class: 'asec-rolepane' });
        let selected = null;
        const showRoles = async (m) => {
          selected = m;
          clear(rolePane);
          if (!m.mapped) { rolePane.append(h('div', { class: 'asec-note' }, `Marque "Mapa" para ${m.db} para escolher funções de banco de dados.`)); return; }
          if (!state.mapRoles.has(m.db)) {
            let info;
            try { info = await dbRoleInfo(s, m.db, m.userId); } catch (e) { rolePane.append(h('div', { class: 'asec-note' }, e.message)); return; }
            state.mapRoles.set(m.db, { orig: info.member, list: checkList(info.roles.map((n) => ({ name: n })), info.member) });
          }
          rolePane.append(h('div', { class: 'asec-sub-title' }, `Associação de função de banco de dados para: ${m.db}`), state.mapRoles.get(m.db).list.el);
        };
        const body = h('tbody');
        const tbl = h('div', { class: 'stable-wrap asec-maptable' }, h('table', { class: 'stable' },
          h('thead', null, h('tr', null, ['Mapa', 'Banco de Dados', 'Usuário', 'Esquema Padrão'].map((t) => h('th', null, t)))), body));
        for (const m of state.maps) {
          const cb = h('input', { type: 'checkbox', checked: m.mapped, disabled: !!m.error });
          const uIn = h('input', { class: 'inp', value: m.user, disabled: !m.mapped, placeholder: isNew ? '' : '' });
          const sIn = h('input', { class: 'inp', value: m.schema, disabled: !m.mapped });
          cb.onchange = () => {
            m.mapped = cb.checked; uIn.disabled = sIn.disabled = !cb.checked;
            if (cb.checked && !m.user) { m.user = (f.name.value || orig.name).trim(); uIn.value = m.user; }
            showRoles(m);
          };
          uIn.onchange = () => (m.user = uIn.value.trim());
          sIn.onchange = () => (m.schema = sIn.value.trim());
          const tr = h('tr', { title: m.error || '', onclick: () => { body.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel')); tr.classList.add('sel'); showRoles(m); } },
            h('td', { class: 'c' }, cb), h('td', null, icon('database'), ' ', m.db), h('td', null, uIn), h('td', null, sIn));
          body.append(tr);
        }
        host.replaceWith(h('div', { class: 'asec-map' }, h('div', { class: 'asec-note' }, 'Usuários mapeados para este logon:'), tbl, rolePane));
        if (state.maps[0]) showRoles(state.maps[0]);
      })()),
    },
    {
      title: 'Itens Protegíveis', icon: 'security', render: (c) => {
        const perms = S.SERVER_PERMISSIONS.filter((p) => p !== 'CONNECT SQL');
        for (const p of Object.keys(permOrig)) if (!perms.includes(p)) perms.push(p);
        state.grid = permissionGrid(perms, permOrig, permGrantors);
        c.append(h('div', { class: 'asec-note' }, 'Permissões de servidor para: ' + (orig.name || 'o novo logon')), state.grid.el);
      },
    },
    {
      title: 'Status', icon: 'info', render: (c) => {
        const conn = [h('label', { class: 'chk' }, h('input', { type: 'radio', name: 'asec-conn', checked: !state.status.connectDeny, onchange: () => (state.status.connectDeny = false) }), h('span', null, 'Conceder')),
          h('label', { class: 'chk' }, h('input', { type: 'radio', name: 'asec-conn', checked: state.status.connectDeny, onchange: () => (state.status.connectDeny = true) }), h('span', null, 'Negar'))];
        const en = [h('label', { class: 'chk' }, h('input', { type: 'radio', name: 'asec-en', checked: !state.status.disabled, onchange: () => (state.status.disabled = false) }), h('span', null, 'Habilitado')),
          h('label', { class: 'chk' }, h('input', { type: 'radio', name: 'asec-en', checked: state.status.disabled, onchange: () => (state.status.disabled = true) }), h('span', null, 'Desabilitado'))];
        c.append(h('div', { class: 'asec-form' },
          h('fieldset', { class: 'group' }, h('legend', null, 'Permissão para se conectar ao mecanismo de banco de dados'), ...conn),
          h('fieldset', { class: 'group' }, h('legend', null, 'Logon'), ...en),
          h('div', { class: 'asec-note' }, `O logon está bloqueado: ${orig.locked ? 'Sim' : 'Não'}`)));
      },
    },
  ];

  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i); // renderiza todas as páginas para ler seus estados
    await state.mapsP;
    dlg.showPage(back);
    const cur = {
      name: (isNew ? f.name.value : orig.name).trim(), password: f.password.value, confirm: f.confirm.value,
      oldPassword: f.useOld.checked ? f.oldPassword.value : '', checkPolicy: f.policy.checked, checkExpiration: f.expiration.checked,
      mustChange: f.mustChange.checked, defaultDb: f.defDb.value, defaultLang: f.defLang.value, credential: f.useCred.checked ? f.cred.value : '',
      disabled: state.status.disabled, unlock: f.unlock.checked, windows: isNew ? f.kind.value === 'windows' : orig.windows,
    };
    const bad = S.validateLogin(cur, isNew);
    if (bad) { dlg.showPage(0); throw new Error(bad); }
    const plan = [];
    const login = cur.name;
    if (isNew) plan.push(S.step(null, S.createLoginSql(cur)));
    else for (const q of S.alterLoginSql(orig, cur)) plan.push(S.step(null, q));
    if (isNew && cur.disabled) plan.push(S.step(null, `ALTER LOGIN ${qn(login)} DISABLE`));
    const roleNow = state.roles.get();
    for (const q of S.serverRolesSql(login, orig.roles.filter((r) => r !== 'public'), roleNow)) plan.push(S.step(null, q));
    const permNow = state.grid.get();
    for (const q of S.permDiffSql({ kind: 'server' }, login, permOrig, permNow)) plan.push(S.step(null, q));
    if (state.status.connectDeny !== origConnectDeny) plan.push(S.step(null, state.status.connectDeny ? `DENY CONNECT SQL TO ${qn(login)}` : `GRANT CONNECT SQL TO ${qn(login)}`));
    const maps = state.maps.map((m) => ({ ...m, roles: state.mapRoles.has(m.db) ? { orig: state.mapRoles.get(m.db).orig, cur: state.mapRoles.get(m.db).list.get() } : { orig: [], cur: [] } }));
    for (const p of S.mappingPlan(login, maps)) plan.push(p);
    const folders = [{ folder: 'logins' }, ...maps.filter((m) => m.mapped !== !!m.origUser).map((m) => ({ db: m.db, folder: 'users' }))];
    return { plan, folders };
  };

  return adminDialog({ s, title: isNew ? 'Logon - Novo' : `Propriedades do Logon - ${orig.name}`, icon: 'login', width: 820, height: 580, pages, collect });
}

export async function deleteLogin(s, name) {
  const r = await confirmBox(`Excluir o logon '${name}'?\n\nExcluir logons do servidor não exclui os usuários de banco de dados associados a eles. Esses usuários ficarão órfãos.`, 'Excluir Objeto', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  try {
    await studio.exec(s, `DROP LOGIN ${qn(name)}`);
  } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'logins' });
  toast(`Logon '${name}' excluído.`, 'ok');
  return true;
}

// ---------------------------------------------------------------------------------------------
// Função de servidor
// ---------------------------------------------------------------------------------------------
export async function serverRoleProperties(s, role = null) {
  const isNew = !role;
  let orig = { name: '', owner: 'sa', fixed: false, members: [], memberOf: [] };
  let all = [];
  try {
    all = await listServerRoles(s);
    if (!isNew) {
      const [p] = await rowsOf(s, `SELECT p.principal_id, p.is_fixed_role, o.name AS owner FROM sys.server_principals p LEFT JOIN sys.server_principals o ON o.principal_id = p.owning_principal_id WHERE p.name = ${qs(role)}`);
      if (!p) throw new Error(`A função de servidor '${role}' não existe.`);
      const [mem, mof] = await Promise.all([
        rowsOf(s, `SELECT m.name FROM sys.server_role_members rm JOIN sys.server_principals m ON m.principal_id = rm.member_principal_id WHERE rm.role_principal_id = ${num(p.principal_id)} ORDER BY m.name`),
        rowsOf(s, `SELECT r.name FROM sys.server_role_members rm JOIN sys.server_principals r ON r.principal_id = rm.role_principal_id WHERE rm.member_principal_id = ${num(p.principal_id)} ORDER BY r.name`),
      ]);
      orig = { name: role, owner: str(p.owner), fixed: num(p.is_fixed_role) === 1 || role === 'public', members: mem.map((x) => x.name), memberOf: mof.map((x) => x.name) };
    }
  } catch (e) { return showError(e); }

  const nameIn = input(orig.name, { disabled: !isNew, style: 'width:100%' });
  const ownerIn = input(orig.owner || 'sa', { disabled: !isNew });
  let members = [...orig.members];
  const memBody = h('div', { class: 'asec-members' });
  let selMember = null;
  const drawMembers = () => {
    clear(memBody);
    for (const m of members) memBody.append(h('div', { class: 'asec-member' + (m === selMember ? ' sel' : ''), onclick: () => { selMember = m; drawMembers(); } }, icon('login'), h('span', null, m)));
    if (!members.length) memBody.append(h('div', { class: 'asec-empty' }, 'Nenhum membro.'));
  };
  drawMembers();
  const fixedNote = orig.fixed ? h('div', { class: 'asec-note' }, 'Funções de servidor fixas não podem ser renomeadas; a associação pode ser alterada conforme as permissões.') : null;
  const pages = [
    {
      title: 'Geral', icon: 'role', render: (c) => {
        c.append(h('div', { class: 'asec-form' },
          field('Nome da função de servidor:', nameIn),
          pickerField('Proprietário:', ownerIn, () => selectDialog({ title: 'Selecionar Logon', load: () => listLogins(s), multi: false }), { title: 'Procurar logons' }),
          fixedNote,
          h('div', { class: 'asec-sub-title' }, 'Membros desta função de servidor:'), memBody,
          h('div', { class: 'asec-btnrow' },
            h('button', { class: 'btn', type: 'button', onclick: async () => {
              const r = await selectDialog({ title: 'Selecionar Logons', load: async () => [...await listLogins(s), ...all.filter((x) => x.name !== orig.name && x.name !== 'public').map((x) => ({ name: x.name, icon: 'role', kind: 'Função de servidor' }))], exclude: members });
              if (r) { members.push(...r); drawMembers(); }
            } }, 'Adicionar...'),
            h('button', { class: 'btn', type: 'button', onclick: () => { if (selMember) { members = members.filter((m) => m !== selMember); selMember = null; drawMembers(); } } }, 'Remover'))));
      },
    },
  ];
  if (!isNew) {
    pages.push({
      title: 'Associações', icon: 'security', render: (c) => {
        c.append(h('div', { class: 'asec-note' }, 'Funções de servidor das quais esta função é membro:'),
          checkList(all.filter((r) => r.name !== orig.name && r.name !== 'public').map((r) => ({ name: r.name, disabled: true })), orig.memberOf, { empty: 'Nenhuma função.' }).el);
      },
    });
  }
  const collect = async (dlg) => {
    const name = (isNew ? nameIn.value : orig.name).trim();
    if (!name) throw new Error('O nome da função de servidor é obrigatório.');
    const plan = [];
    if (isNew) plan.push(S.step(null, S.createServerRoleSql(name, ownerIn.value.trim() && ownerIn.value.trim() !== 'sa' ? ownerIn.value.trim() : '')));
    for (const q of S.roleMembersSql('server', name, orig.members, members)) plan.push(S.step(null, q));
    return { plan, folders: [{ folder: 'server-roles' }] };
  };
  return adminDialog({ s, title: isNew ? 'Função de Servidor - Nova' : `Propriedades da Função de Servidor - ${orig.name}`, icon: 'role', width: 640, height: 480, pages, collect });
}

// ---------------------------------------------------------------------------------------------
// Credencial
// ---------------------------------------------------------------------------------------------
export async function credentialProperties(s, name = null) {
  const isNew = !name;
  let orig = null;
  if (!isNew) {
    try {
      const [c] = await rowsOf(s, `SELECT name, credential_identity FROM sys.credentials WHERE name = ${qs(name)}`);
      if (!c) throw new Error(`A credencial '${name}' não existe.`);
      orig = { name: c.name, identity: str(c.credential_identity) };
    } catch (e) { return showError(e); }
  }
  const nameIn = input(orig?.name || '', { disabled: !isNew, style: 'width:100%' });
  const idIn = input(orig?.identity || '', { style: 'width:100%' });
  const pw = pwd(), pw2 = pwd();
  const content = h('div', { class: 'asec-form' }, field('Nome da credencial:', nameIn), field('Identidade:', idIn), field('Senha:', pw), field('Confirmar senha:', pw2),
    isNew ? null : h('div', { class: 'asec-note' }, 'Deixe a senha em branco para mantê-la.'));
  const collect = async () => {
    const cur = { name: (isNew ? nameIn.value : orig.name).trim(), identity: idIn.value.trim(), secret: pw.value };
    if (!cur.name) throw new Error('O nome da credencial é obrigatório.');
    if (!cur.identity) throw new Error('A identidade é obrigatória.');
    if (pw.value !== pw2.value) throw new Error('A senha e a confirmação da senha não coincidem.');
    const q = S.credentialSql(orig, cur);
    return { plan: q ? [S.step(null, q)] : [], folders: [{ folder: 'credentials' }] };
  };
  return adminDialog({ s, title: isNew ? 'Nova Credencial' : `Propriedades da Credencial - ${name}`, icon: 'credential', width: 520, content, collect });
}

export async function deleteCredential(s, name) {
  const r = await confirmBox(`Excluir a credencial '${name}'?`, 'Excluir Objeto', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  try { await studio.exec(s, `DROP CREDENTIAL ${qn(name)}`); } catch (e) { await showError(e); return false; }
  studio.emit('objects-changed', { server: s, folder: 'credentials' });
  return true;
}
