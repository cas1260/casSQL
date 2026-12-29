// Segurança no nível de banco: usuários, funções de banco, esquemas e permissões de objeto.
import { studio } from '../studio.js';
import { qn, qs, q2 } from '../sql.js';
import { confirmBox, showError, toast, errText } from '../ui.js';
import {
  h, icon, clear, field, input, checkbox, select,
  rowsOf, num, str, adminDialog, selectDialog, pickerField, permissionGrid, extPropsGrid, checkList,
} from './security-ui.js';
import * as S from './security-sql.js';

const pwd = (attrs = {}) => h('input', { class: 'inp', type: 'password', autocomplete: 'new-password', ...attrs });
const radio = (name, label, checked, onchange, disabled) => h('label', { class: 'chk' }, h('input', { type: 'radio', name, checked, disabled, onchange }), h('span', null, label));

// Listas de um banco --------------------------------------------------------------------------
export const listDbPrincipals = (s, db, types = ['S', 'U', 'R']) => rowsOf(s,
  `SELECT name, type, is_fixed_role FROM ${qn(db)}.sys.database_principals WHERE type IN (${types.map(qs).join(',')}) AND name NOT IN ('INFORMATION_SCHEMA','sys') ORDER BY name`)
  .then((r) => r.map((x) => ({ name: x.name, icon: x.type === 'R' ? 'role' : 'user', kind: x.type === 'R' ? 'Função de banco de dados' : 'Usuário' })));
export const listSchemas = (s, db) => rowsOf(s, `SELECT name FROM ${qn(db)}.sys.schemas WHERE name NOT IN ('INFORMATION_SCHEMA','sys') ORDER BY name`).then((r) => r.map((x) => ({ name: x.name, icon: 'schema' })));

async function principalIdMap(s, db) {
  const r = await rowsOf(s, `SELECT principal_id, name FROM ${qn(db)}.sys.database_principals`);
  return new Map(r.map((x) => [num(x.principal_id), x.name]));
}

async function extPropsOf(s, db, cls, major, minor = 0) {
  const r = await rowsOf(s, `SELECT name, CAST(value AS nvarchar(max)) AS value FROM ${qn(db)}.sys.extended_properties WHERE class = ${cls} AND major_id = ${major} AND minor_id = ${minor} ORDER BY name`).catch(() => []);
  return r.map((x) => ({ name: x.name, value: str(x.value) }));
}

// ---------------------------------------------------------------------------------------------
// Usuário de banco de dados
// ---------------------------------------------------------------------------------------------
export async function userProperties(s, db, name = null) {
  const isNew = !name;
  let orig = { name: '', type: 'login', login: '', schema: 'dbo', id: 0, roles: [], owned: [], ext: [] };
  let schemas = [], roles = [], pnames = new Map(), fixedUser = false;
  try {
    [schemas, roles] = await Promise.all([listSchemas(s, db), rowsOf(s, `SELECT name FROM ${qn(db)}.sys.database_principals WHERE type = 'R' AND name <> 'public' ORDER BY is_fixed_role DESC, name`)]);
    if (!isNew) {
      const [u] = await rowsOf(s, `SELECT u.principal_id, u.name, u.default_schema_name, u.authentication_type, u.sid, sp.name AS login
        FROM ${qn(db)}.sys.database_principals u LEFT JOIN sys.server_principals sp ON sp.sid = u.sid WHERE u.name = ${qs(name)} AND u.type IN ('S','U')`);
      if (!u) throw new Error(`O usuário '${name}' não existe no banco '${db}'.`);
      const id = num(u.principal_id);
      const [mem, owned, ext] = await Promise.all([
        rowsOf(s, `SELECT r.name FROM ${qn(db)}.sys.database_role_members m JOIN ${qn(db)}.sys.database_principals r ON r.principal_id = m.role_principal_id WHERE m.member_principal_id = ${id}`),
        rowsOf(s, `SELECT name FROM ${qn(db)}.sys.schemas WHERE principal_id = ${id}`),
        extPropsOf(s, db, 4, id),
      ]);
      const type = num(u.authentication_type) === 1 && u.login ? 'login' : num(u.authentication_type) === 2 ? 'password' : u.login ? 'login' : 'nologin';
      orig = { name: u.name, type, login: str(u.login), schema: str(u.default_schema_name), id, roles: mem.map((x) => x.name).filter((n) => n !== 'public'), owned: owned.map((x) => x.name), ext };
      fixedUser = id <= 4 && u.name !== undefined && ['dbo', 'guest'].includes(u.name);
    }
  } catch (e) { return showError(e); }

  const st = { type: orig.type };
  const nameIn = input(orig.name, { style: 'width:100%' });
  const loginIn = input(orig.login, { disabled: orig.type !== 'login' });
  const schemaIn = input(orig.schema, {});
  const passIn = pwd({ disabled: true }), pass2 = pwd({ disabled: true });
  const warn = h('div', { class: 'asec-note', hidden: true }, 'Usuários com senha (contidos) exigem que o banco seja parcialmente contido (CONTAINMENT = PARTIAL); o casSQL pode recusar este tipo de usuário.');
  const sync = () => {
    loginIn.disabled = st.type !== 'login';
    passIn.disabled = pass2.disabled = st.type !== 'password' || !isNew;
    warn.hidden = st.type !== 'password';
  };
  const typeBox = h('fieldset', { class: 'group' }, h('legend', null, 'Tipo de usuário'),
    radio('asec-utype', 'Usuário SQL com logon', st.type === 'login', () => { st.type = 'login'; sync(); }, !isNew),
    radio('asec-utype', 'Usuário SQL sem logon', st.type === 'nologin', () => { st.type = 'nologin'; sync(); }, !isNew),
    radio('asec-utype', 'Usuário SQL com senha (contido)', st.type === 'password', () => { st.type = 'password'; sync(); }, !isNew));
  sync();

  const owned = checkList(schemas.map((x) => ({ name: x.name })), orig.owned, { icon: 'schema', empty: 'Nenhum esquema.' });
  const member = checkList(roles.map((r) => ({ name: r.name })), orig.roles, { empty: 'Nenhuma função de banco de dados.' });
  const ext = extPropsGrid(orig.ext);
  const sec = { target: null, grid: null, perms: new Map(), objs: [] };
  const pages = [
    {
      title: 'Geral', icon: 'user', render: (c) => c.append(h('div', { class: 'asec-form' }, typeBox, warn,
        field('Nome de usuário:', nameIn),
        pickerField('Nome de logon:', loginIn, () => selectDialog({ title: 'Selecionar Logon', load: () => import('./security.js').then((m) => m.listLogins(s)), multi: false })),
        isNew ? field('Senha:', passIn) : null, isNew ? field('Confirmar senha:', pass2) : null,
        pickerField('Esquema padrão:', schemaIn, () => selectDialog({ title: 'Selecionar Esquema', load: () => listSchemas(s, db), multi: false })))),
    },
    {
      title: 'Esquemas Próprios', icon: 'schema', render: (c) => c.append(h('div', { class: 'asec-note' }, 'Esquemas pertencentes a este usuário:'), owned.el),
    },
    {
      title: 'Associação', icon: 'role', render: (c) => c.append(h('div', { class: 'asec-note' }, 'Associação à função de banco de dados:'), member.el),
    },
  ];
  pages.push(securablesPage(s, db, () => (isNew ? (nameIn.value.trim() || null) : orig.name), sec, isNew));
  pages.push({ title: 'Propriedades Estendidas', icon: 'info', render: (c) => c.append(ext.el) });

  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i);
    dlg.showPage(back);
    const cur = { name: nameIn.value.trim(), type: st.type, login: loginIn.value.trim(), schema: schemaIn.value.trim(), password: passIn.value };
    if (!cur.name) { dlg.showPage(0); throw new Error('O nome de usuário é obrigatório.'); }
    if (isNew && cur.type === 'login' && !cur.login) { dlg.showPage(0); throw new Error('Informe o nome do logon para este usuário.'); }
    if (isNew && cur.type === 'password' && (!cur.password || cur.password !== pass2.value)) { dlg.showPage(0); throw new Error('Informe a senha e a confirmação (devem coincidir).'); }
    const plan = [];
    let user = cur.name;
    if (isNew) plan.push(S.step(db, S.createUserSql(cur)));
    else {
      const a = S.alterUserSql(orig, { ...cur, login: cur.type === 'login' ? cur.login : '' });
      for (const q of a.statements) plan.push(S.step(db, q));
      user = a.name;
    }
    for (const sc of S.memberDiff(orig.owned, owned.get()).add) plan.push(S.step(db, S.authorizeSql('SCHEMA', sc, user)));
    for (const q of S.dbRolesSql(user, orig.roles, member.get())) plan.push(S.step(db, q));
    for (const q of securablePlan(sec, user)) plan.push(S.step(db, q));
    const level = [['USER', user]];
    for (const q of S.extPropsSql(level, orig.ext, ext.get())) plan.push(S.step(db, q));
    const owners = S.memberDiff(orig.owned, owned.get()).add.map((sc) => ({ kind: 'schema', name: sc, owner: user }));
    return { plan, owners, folders: [{ db, folder: 'users' }] };
  };
  return adminDialog({ s, db, title: isNew ? 'Usuário de Banco de Dados - Novo' : `Usuário de Banco de Dados - ${orig.name}`, icon: 'user', width: 820, height: 580, pages, collect });
}

// ---------------------------------------------------------------------------------------------
// Página "Itens Protegíveis" (usuário e função de banco): Pesquisar → objetos → grade de permissões
// ---------------------------------------------------------------------------------------------
const OBJ_TYPES = [['U', 'Tabelas'], ['V', 'Exibições'], ['P', 'Procedimentos armazenados'], ['FN', 'Funções escalares'], ['IF', 'Funções com valor de tabela embutidas'], ['TF', 'Funções com valor de tabela'], ['SO', 'Sequências'], ['SN', 'Sinônimos']];

async function listObjects(s, db, { types, schema }) {
  const w = [`o.is_ms_shipped = 0`, `o.type IN (${(types?.length ? types : OBJ_TYPES.map((t) => t[0])).map(qs).join(',')})`];
  if (schema) w.push(`sc.name = ${qs(schema)}`);
  const r = await rowsOf(s, `SELECT o.object_id, o.name, o.type, sc.name AS schema_name FROM ${qn(db)}.sys.objects o JOIN ${qn(db)}.sys.schemas sc ON sc.schema_id = o.schema_id WHERE ${w.join(' AND ')} ORDER BY sc.name, o.name`);
  return r.map((x) => ({ id: num(x.object_id), name: x.name, schema: x.schema_name, type: S.normObjType(x.type), kind: 'object' }));
}

/** Diálogo "Adicionar Objetos". Retorna lista de alvos [{kind:'object'|'schema'|'database', ...}] ou null. */
export function addObjectsDialog(s, db) {
  const st = { mode: 'specific', types: new Set(), schema: '' };
  const host = h('div', { class: 'asec-addobj' });
  const typeList = checkList(OBJ_TYPES.map(([c, n]) => ({ name: n, code: c })), [], { icon: 'table' });
  const schemaSel = select([], '');
  const draw = () => {
    clear(host);
    if (st.mode === 'types') host.append(h('div', { class: 'asec-note' }, 'Selecione os tipos de objeto:'), typeList.el);
    if (st.mode === 'schema') host.append(field('Nome do esquema:', schemaSel));
    if (st.mode === 'specific') host.append(h('div', { class: 'asec-note' }, 'Clique em OK e escolha os objetos específicos a adicionar.'));
  };
  listSchemas(s, db).then((l) => { schemaSel.replaceChildren(...l.map((x) => h('option', { value: x.name }, x.name))); schemaSel.value = 'dbo'; });
  const body = h('div', { class: 'asec-form' },
    h('div', { class: 'asec-note' }, 'Selecione uma das opções a seguir:'),
    radio('asec-add', 'Objetos específicos...', true, () => { st.mode = 'specific'; draw(); }),
    radio('asec-add', 'Todos os objetos dos tipos...', false, () => { st.mode = 'types'; draw(); }),
    radio('asec-add', 'Todos os objetos pertencentes ao esquema...', false, () => { st.mode = 'schema'; draw(); }),
    host);
  draw();
  return import('../ui.js').then(({ showDialog }) => showDialog({
    title: 'Adicionar Objetos', width: 520, height: 420, content: body,
    buttons: [{
      text: 'OK', primary: true, onClick: async (dlg) => {
        if (st.mode === 'specific') {
          const all = await listObjects(s, db, {});
          const names = await selectDialog({ title: 'Selecionar Objetos', load: async () => all.map((o) => ({ name: `${o.schema}.${o.name}`, icon: 'table', kind: OBJ_TYPES.find((t) => t[0] === o.type)?.[1] || '' })) });
          if (!names) return false;
          return names.map((n) => all.find((o) => `${o.schema}.${o.name}` === n)).filter(Boolean);
        }
        if (st.mode === 'types') {
          const sel = typeList.get();
          if (!sel.length) { dlg.setStatus('Selecione ao menos um tipo.', 'error'); return false; }
          return listObjects(s, db, { types: OBJ_TYPES.filter((t) => sel.includes(t[1])).map((t) => t[0]) });
        }
        return listObjects(s, db, { schema: schemaSel.value });
      },
    }, { text: 'Cancelar', cancel: true }],
  }).result.then((r) => (Array.isArray(r) ? r : null)));
}

/** sec = {perms: Map(chave → {target, orig, grid})}; devolve os comandos do que mudou, para o principal dado. */
export function securablePlan(sec, principal) {
  const out = [];
  for (const e of sec.perms.values()) {
    if (!e.grid) continue;
    for (const q of S.permDiffSql(e.target, principal, e.orig, e.grid.get())) out.push(q);
  }
  return out;
}
const targetKey = (t) => (t.kind === 'object' ? `o:${t.schema}.${t.name}` : t.kind === 'schema' ? `s:${t.name}` : 'd');
const targetLabel = (t) => (t.kind === 'object' ? `${t.schema}.${t.name}` : t.kind === 'schema' ? t.name : 'Banco de dados');

/** Carrega permissões existentes de um principal em todo o banco: devolve entradas {target, orig, grantors}. */
async function loadPrincipalPerms(s, db, principalName) {
  const names = await principalIdMap(s, db);
  const [pr] = await rowsOf(s, `SELECT principal_id FROM ${qn(db)}.sys.database_principals WHERE name = ${qs(principalName)}`);
  if (!pr) return [];
  const rows = await rowsOf(s, `SELECT p.class, p.major_id, p.minor_id, p.permission_name, p.state, p.grantor_principal_id,
      o.name AS obj_name, o.type AS obj_type, os.name AS obj_schema, sc.name AS schema_name
    FROM ${qn(db)}.sys.database_permissions p
    LEFT JOIN ${qn(db)}.sys.objects o ON p.class = 1 AND o.object_id = p.major_id
    LEFT JOIN ${qn(db)}.sys.schemas os ON os.schema_id = o.schema_id
    LEFT JOIN ${qn(db)}.sys.schemas sc ON p.class = 3 AND sc.schema_id = p.major_id
    WHERE p.grantee_principal_id = ${num(pr.principal_id)} AND p.class IN (0, 1, 3)`);
  const map = new Map();
  for (const r of rows) {
    const cls = num(r.class);
    const t = cls === 0 ? { kind: 'database' } : cls === 3 ? { kind: 'schema', name: r.schema_name } : { kind: 'object', schema: r.obj_schema, name: r.obj_name, type: S.normObjType(r.obj_type) };
    if (cls === 1 && !r.obj_name) continue;
    const k = targetKey(t);
    if (!map.has(k)) map.set(k, { target: t, rows: [], grantors: {} });
    // permissões de coluna (minor_id > 0) só fazem o objeto aparecer na lista; são editadas em Permissões do objeto
    if (num(r.minor_id) !== 0) continue;
    map.get(k).rows.push(r);
    map.get(k).grantors[String(r.permission_name).toUpperCase()] = names.get(num(r.grantor_principal_id)) || '';
  }
  return [...map.values()].map((e) => ({ target: e.target, orig: S.permMap(e.rows), grantors: e.grantors }));
}

function permsFor(t) {
  if (t.kind === 'database') return S.DB_PERMISSIONS;
  if (t.kind === 'schema') return S.SCHEMA_PERMISSIONS;
  return S.objectPermissionList(t.type);
}

export function securablesPage(s, db, principalName, sec, isNew) {
  return {
    title: 'Itens Protegíveis', icon: 'security',
    render: async (c) => {
      const list = h('div', { class: 'asec-secList' });
      const gridHost = h('div', { class: 'asec-secGrid' }, h('div', { class: 'asec-note' }, 'Selecione um item protegível para ver suas permissões.'));
      let current = null;
      const show = (e) => {
        current = e;
        clear(gridHost);
        if (!e.grid) e.grid = permissionGrid(permsFor(e.target), e.orig, e.grantors);
        gridHost.append(h('div', { class: 'asec-sub-title' }, `Permissões para ${targetLabel(e.target)}:`), e.grid.el);
        draw();
      };
      const draw = () => {
        clear(list);
        for (const e of sec.perms.values()) {
          list.append(h('div', { class: 'asec-secRow' + (e === current ? ' sel' : ''), onclick: () => show(e) }, icon(e.target.kind === 'schema' ? 'schema' : e.target.kind === 'database' ? 'database' : 'table'), h('span', null, targetLabel(e.target))));
        }
        if (!sec.perms.size) list.append(h('div', { class: 'asec-empty' }, 'Nenhum item protegível.'));
      };
      const add = (t, orig = {}, grantors = {}) => {
        const k = targetKey(t);
        if (!sec.perms.has(k)) sec.perms.set(k, { target: t, orig, grantors, grid: null });
        return sec.perms.get(k);
      };
      try {
        const name = principalName();
        if (!isNew && name) for (const e of await loadPrincipalPerms(s, db, name)) add(e.target, e.orig, e.grantors);
      } catch (e) { c.append(h('div', { class: 'asec-note' }, errText(e))); }
      const btns = h('div', { class: 'asec-btnrow' },
        h('button', { class: 'btn', type: 'button', onclick: async () => {
          const r = await addObjectsDialog(s, db);
          if (!r) return;
          let last = null;
          for (const o of r) last = add({ kind: 'object', schema: o.schema, name: o.name, type: o.type });
          if (last) show(last); else draw();
        } }, icon('find'), ' Pesquisar...'),
        h('button', { class: 'btn', type: 'button', onclick: () => show(add({ kind: 'database' })) }, 'Banco de dados'),
        h('button', { class: 'btn', type: 'button', onclick: async () => {
          const r = await selectDialog({ title: 'Selecionar Esquema', load: () => listSchemas(s, db), multi: false });
          if (r) show(add({ kind: 'schema', name: r[0] }));
        } }, 'Esquema...'));
      c.append(h('div', { class: 'asec-sec' }, h('div', null, h('div', { class: 'asec-sub-title' }, 'Itens protegíveis:'), list, btns), gridHost));
      draw();
    },
  };
}
