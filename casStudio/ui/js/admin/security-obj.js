// Função de banco de dados, esquema e permissões de objeto.
import { studio } from '../studio.js';
import { qn, qs, q2 } from '../sql.js';
import { showError, errText, showDialog } from '../ui.js';
import { h, icon, clear, field, input, select, rowsOf, num, str, adminDialog, selectDialog, pickerField, permissionGrid, extPropsGrid, checkList } from './security-ui.js';
import * as S from './security-sql.js';
import { listDbPrincipals, listSchemas, securablesPage, securablePlan } from './security-db.js';

const memberList = (get, set, draw) => ({ get, set, draw });

// ---------------------------------------------------------------------------------------------
// Função de banco de dados
// ---------------------------------------------------------------------------------------------
export async function databaseRoleProperties(s, db, name = null) {
  const isNew = !name;
  let orig = { name: '', owner: 'dbo', fixed: false, id: 0, members: [], owned: [], ext: [] };
  let schemas = [];
  try {
    schemas = await listSchemas(s, db);
    if (!isNew) {
      const [r] = await rowsOf(s, `SELECT p.principal_id, p.is_fixed_role, o.name AS owner FROM ${qn(db)}.sys.database_principals p LEFT JOIN ${qn(db)}.sys.database_principals o ON o.principal_id = p.owning_principal_id WHERE p.name = ${qs(name)} AND p.type = 'R'`);
      if (!r) throw new Error(`A função '${name}' não existe no banco '${db}'.`);
      const id = num(r.principal_id);
      const [mem, owned, ext] = await Promise.all([
        rowsOf(s, `SELECT m.name FROM ${qn(db)}.sys.database_role_members rm JOIN ${qn(db)}.sys.database_principals m ON m.principal_id = rm.member_principal_id WHERE rm.role_principal_id = ${id} ORDER BY m.name`),
        rowsOf(s, `SELECT name FROM ${qn(db)}.sys.schemas WHERE principal_id = ${id}`),
        rowsOf(s, `SELECT name, CAST(value AS nvarchar(max)) AS value FROM ${qn(db)}.sys.extended_properties WHERE class = 4 AND major_id = ${id} AND minor_id = 0`).catch(() => []),
      ]);
      orig = { name, owner: str(r.owner) || 'dbo', fixed: num(r.is_fixed_role) === 1 || name === 'public', id, members: mem.map((x) => x.name), owned: owned.map((x) => x.name), ext: ext.map((x) => ({ name: x.name, value: str(x.value) })) };
    }
  } catch (e) { return showError(e); }

  const nameIn = input(orig.name, { disabled: !isNew, style: 'width:100%' });
  const ownerIn = input(orig.owner, { disabled: !isNew });
  let members = [...orig.members], selMember = null;
  const memBox = h('div', { class: 'asec-members' });
  const drawMem = () => {
    clear(memBox);
    for (const m of members) memBox.append(h('div', { class: 'asec-member' + (m === selMember ? ' sel' : ''), onclick: () => { selMember = m; drawMem(); } }, icon('user'), h('span', null, m)));
    if (!members.length) memBox.append(h('div', { class: 'asec-empty' }, 'Nenhum membro.'));
  };
  drawMem();
  const owned = checkList(schemas.map((x) => ({ name: x.name })), orig.owned, { icon: 'schema', empty: 'Nenhum esquema.' });
  const ext = extPropsGrid(orig.ext);
  const sec = { perms: new Map() };
  const pages = [
    {
      title: 'Geral', icon: 'role', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Nome da função:', nameIn),
        pickerField('Proprietário:', ownerIn, () => selectDialog({ title: 'Selecionar Usuário ou Função', load: () => listDbPrincipals(s, db), multi: false })),
        orig.fixed ? h('div', { class: 'asec-note' }, 'Função de banco de dados fixa: o nome e o proprietário são somente leitura.') : null,
        h('div', { class: 'asec-sub-title' }, 'Esquemas de propriedade desta função:'), owned.el,
        h('div', { class: 'asec-sub-title' }, 'Membros desta função:'), memBox,
        h('div', { class: 'asec-btnrow' },
          h('button', { class: 'btn', type: 'button', onclick: async () => {
            const r = await selectDialog({ title: 'Selecionar Usuários ou Funções', load: () => listDbPrincipals(s, db), exclude: [...members, orig.name] });
            if (r) { members.push(...r); drawMem(); }
          } }, 'Adicionar...'),
          h('button', { class: 'btn', type: 'button', onclick: () => { if (selMember) { members = members.filter((m) => m !== selMember); selMember = null; drawMem(); } } }, 'Remover')))),
    },
    securablesPage(s, db, () => (isNew ? (nameIn.value.trim() || null) : orig.name), sec, isNew),
    { title: 'Propriedades Estendidas', icon: 'info', render: (c) => c.append(ext.el) },
  ];
  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i);
    dlg.showPage(back);
    const role = (isNew ? nameIn.value : orig.name).trim();
    if (!role) { dlg.showPage(0); throw new Error('O nome da função é obrigatório.'); }
    const plan = [];
    if (isNew) plan.push(S.step(db, S.createRoleSql(role, ownerIn.value.trim() && ownerIn.value.trim() !== 'dbo' ? ownerIn.value.trim() : '')));
    for (const sc of S.memberDiff(orig.owned, owned.get()).add) plan.push(S.step(db, S.authorizeSql('SCHEMA', sc, role)));
    for (const q of S.roleMembersSql('db', role, orig.members, members)) plan.push(S.step(db, q));
    for (const q of securablePlan(sec, role)) plan.push(S.step(db, q));
    for (const q of S.extPropsSql([['ROLE', role]], orig.ext, ext.get())) plan.push(S.step(db, q));
    const ow = ownerIn.value.trim();
    const owners = [
      ...S.memberDiff(orig.owned, owned.get()).add.map((sc) => ({ kind: 'schema', name: sc, owner: role })),
      ...(isNew && ow && ow !== 'dbo' ? [{ kind: 'role', name: role, owner: ow }] : []),
    ];
    return { plan, owners, folders: [{ db, folder: 'roles' }] };
  };
  return adminDialog({ s, db, title: isNew ? 'Função de Banco de Dados - Nova' : `Função de Banco de Dados - ${orig.name}`, icon: 'role', width: 780, height: 580, pages, collect });
}

// ---------------------------------------------------------------------------------------------
// Esquema
// ---------------------------------------------------------------------------------------------
export async function schemaProperties(s, db, name = null) {
  const isNew = !name;
  let orig = { name: '', owner: 'dbo', id: 0, ext: [], perms: new Map() };
  try {
    if (!isNew) {
      const [r] = await rowsOf(s, `SELECT sc.schema_id, o.name AS owner FROM ${qn(db)}.sys.schemas sc LEFT JOIN ${qn(db)}.sys.database_principals o ON o.principal_id = sc.principal_id WHERE sc.name = ${qs(name)}`);
      if (!r) throw new Error(`O esquema '${name}' não existe no banco '${db}'.`);
      const id = num(r.schema_id);
      const [ext, perms, pn] = await Promise.all([
        rowsOf(s, `SELECT name, CAST(value AS nvarchar(max)) AS value FROM ${qn(db)}.sys.extended_properties WHERE class = 3 AND major_id = ${id} AND minor_id = 0`).catch(() => []),
        rowsOf(s, `SELECT p.grantee_principal_id, p.permission_name, p.state, p.grantor_principal_id FROM ${qn(db)}.sys.database_permissions p WHERE p.class = 3 AND p.major_id = ${id}`),
        rowsOf(s, `SELECT principal_id, name FROM ${qn(db)}.sys.database_principals`),
      ]);
      const names = new Map(pn.map((x) => [num(x.principal_id), x.name]));
      const by = new Map();
      for (const p of perms) {
        const g = names.get(num(p.grantee_principal_id));
        if (!g) continue;
        if (!by.has(g)) by.set(g, { rows: [], grantors: {} });
        by.get(g).rows.push(p);
        by.get(g).grantors[String(p.permission_name).toUpperCase()] = names.get(num(p.grantor_principal_id)) || '';
      }
      orig = { name, owner: str(r.owner) || 'dbo', id, ext: ext.map((x) => ({ name: x.name, value: str(x.value) })), perms: new Map([...by].map(([g, v]) => [g, { orig: S.permMap(v.rows), grantors: v.grantors, grid: null }])) };
    }
  } catch (e) { return showError(e); }

  const nameIn = input(orig.name, { disabled: !isNew, style: 'width:100%' });
  const ownerIn = input(orig.owner);
  const ext = extPropsGrid(orig.ext);
  const perms = orig.perms;
  const pages = [
    {
      title: 'Geral', icon: 'schema', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Nome do esquema:', nameIn),
        pickerField('Proprietário do esquema:', ownerIn, () => selectDialog({ title: 'Selecionar Usuário ou Função', load: () => listDbPrincipals(s, db), multi: false })))),
    },
    {
      title: 'Permissões', icon: 'security', render: (c) => {
        const list = h('div', { class: 'asec-secList' });
        const gridHost = h('div', { class: 'asec-secGrid' });
        let cur = null;
        const show = (g) => {
          cur = g;
          const e = perms.get(g);
          clear(gridHost);
          if (!e.grid) e.grid = permissionGrid(S.SCHEMA_PERMISSIONS, e.orig, e.grantors);
          gridHost.append(h('div', { class: 'asec-sub-title' }, `Permissões para ${g}:`), e.grid.el);
          draw();
        };
        const draw = () => {
          clear(list);
          for (const g of perms.keys()) list.append(h('div', { class: 'asec-secRow' + (g === cur ? ' sel' : ''), onclick: () => show(g) }, icon('user'), h('span', null, g)));
          if (!perms.size) list.append(h('div', { class: 'asec-empty' }, 'Nenhum usuário ou função.'));
        };
        draw();
        if (isNew) c.append(h('div', { class: 'asec-note' }, 'As permissões são aplicadas depois da criação do esquema.'));
        c.append(h('div', { class: 'asec-sec' }, h('div', null, h('div', { class: 'asec-sub-title' }, 'Usuários ou funções:'), list,
          h('div', { class: 'asec-btnrow' }, h('button', { class: 'btn', type: 'button', onclick: async () => {
            const r = await selectDialog({ title: 'Selecionar Usuários ou Funções', load: () => listDbPrincipals(s, db), exclude: [...perms.keys()] });
            if (!r) return;
            for (const g of r) perms.set(g, { orig: {}, grantors: {}, grid: null });
            show(r[r.length - 1]);
          } }, icon('add'), ' Pesquisar...'))), gridHost));
      },
    },
    { title: 'Propriedades Estendidas', icon: 'info', render: (c) => c.append(ext.el) },
  ];
  const collect = async (dlg) => {
    const back = dlg.page ?? 0;
    for (let i = 0; i < pages.length; i++) dlg.showPage(i);
    dlg.showPage(back);
    const sc = (isNew ? nameIn.value : orig.name).trim();
    if (!sc) { dlg.showPage(0); throw new Error('O nome do esquema é obrigatório.'); }
    const owner = ownerIn.value.trim();
    const plan = [];
    if (isNew) plan.push(S.step(db, S.createSchemaSql(sc, owner && owner !== 'dbo' ? owner : '')));
    else if (owner && owner !== orig.owner) plan.push(S.step(db, S.authorizeSql('SCHEMA', sc, owner)));
    for (const [g, e] of perms) {
      if (!e.grid) continue;
      for (const q of S.permDiffSql({ kind: 'schema', name: sc }, g, e.orig, e.grid.get())) plan.push(S.step(db, q));
    }
    for (const q of S.extPropsSql([['SCHEMA', sc]], orig.ext, ext.get())) plan.push(S.step(db, q));
    const owners = (isNew && owner && owner !== 'dbo') || (!isNew && owner && owner !== orig.owner) ? [{ kind: 'schema', name: sc, owner }] : [];
    return { plan, owners, folders: [{ db, folder: 'schemas' }] };
  };
  return adminDialog({ s, db, title: isNew ? 'Esquema - Novo' : `Propriedades do Esquema - ${orig.name}`, icon: 'schema', width: 760, height: 540, pages, collect });
}

// ---------------------------------------------------------------------------------------------
// Permissões de objeto (página "Permissões" do SSMS)
// ---------------------------------------------------------------------------------------------
/** obj = {schema, name, type|objectType} (tabela, view, procedimento, função...). */
export async function objectPermissions(s, db, obj) {
  const schema = obj.schema || 'dbo', name = obj.name;
  let type = S.normObjType(obj.type || obj.objectType);
  let columns = [], pnames = new Map();
  try {
    const [o] = await rowsOf(s, `SELECT o.object_id, o.type FROM ${qn(db)}.sys.objects o JOIN ${qn(db)}.sys.schemas sc ON sc.schema_id = o.schema_id WHERE sc.name = ${qs(schema)} AND o.name = ${qs(name)}`);
    if (!o) throw new Error(`O objeto '${schema}.${name}' não existe no banco '${db}'.`);
    type = S.normObjType(o.type);
    obj = { ...obj, id: num(o.object_id) };
    if (S.hasColumns(type)) columns = (await rowsOf(s, `SELECT name, column_id FROM ${qn(db)}.sys.columns WHERE object_id = ${obj.id} ORDER BY column_id`)).map((c) => ({ name: c.name, id: num(c.column_id) }));
    pnames = new Map((await rowsOf(s, `SELECT principal_id, name FROM ${qn(db)}.sys.database_principals`)).map((x) => [num(x.principal_id), x.name]));
  } catch (e) { return showError(e); }
  const target = { kind: 'object', schema, name, type };
  const perms = S.objectPermissionList(type);

  const all = await rowsOf(s, `SELECT p.grantee_principal_id, p.minor_id, p.permission_name, p.state, p.grantor_principal_id FROM ${qn(db)}.sys.database_permissions p WHERE p.class = 1 AND p.major_id = ${obj.id}`);
  const ents = new Map(); // principal → {orig, grantors, grid, cols: Map(perm → {col → estado}) , colOrig}
  const entry = (g) => {
    if (!ents.has(g)) ents.set(g, { orig: {}, grantors: {}, grid: null, colOrig: {}, colCur: null });
    return ents.get(g);
  };
  const colName = new Map(columns.map((c) => [c.id, c.name]));
  for (const p of all) {
    const g = pnames.get(num(p.grantee_principal_id));
    if (!g) continue;
    const e = entry(g);
    const perm = String(p.permission_name).toUpperCase();
    if (num(p.minor_id) === 0) { e.orig[perm] = p.state; e.grantors[perm] = pnames.get(num(p.grantor_principal_id)) || ''; }
    else if (colName.has(num(p.minor_id))) { (e.colOrig[perm] ||= {})[colName.get(num(p.minor_id))] = p.state; }
  }

  const list = h('div', { class: 'asec-secList' });
  const gridHost = h('div', { class: 'asec-secGrid' }, h('div', { class: 'asec-note' }, 'Selecione um usuário ou função.'));
  const effHost = h('div', { class: 'asec-eff' });
  let cur = null, tab = 'exp';
  const tabs = h('div', { class: 'asec-tabs' });

  const drawList = () => {
    clear(list);
    for (const g of ents.keys()) list.append(h('div', { class: 'asec-secRow' + (g === cur ? ' sel' : ''), onclick: () => show(g) }, icon('user'), h('span', null, g)));
    if (!ents.size) list.append(h('div', { class: 'asec-empty' }, 'Nenhum usuário ou função com permissões explícitas.'));
  };
  const colsDialog = (g) => {
    const e = entry(g);
    e.colCur ||= JSON.parse(JSON.stringify(e.colOrig));
    const permsC = S.COLUMN_PERMISSIONS.filter((p) => perms.includes(p));
    const pSel = select(permsC, permsC[0]);
    const body = h('div', { class: 'asec-colbody' });
    const draw = () => {
      clear(body);
      const m = (e.colCur[pSel.value] ||= {});
      const tb = h('tbody');
      for (const c of columns) {
        const st = m[c.name] || null;
        const mk = (val, label) => h('input', { type: 'checkbox', checked: st === val || (val === 'G' && st === 'W'), onchange: (ev) => { if (ev.target.checked) m[c.name] = val; else delete m[c.name]; draw(); } });
        tb.append(h('tr', null, h('td', null, c.name), h('td', { class: 'c' }, mk('G')), h('td', { class: 'c' }, h('input', { type: 'checkbox', checked: st === 'W', onchange: (ev) => { if (ev.target.checked) m[c.name] = 'W'; else if (m[c.name] === 'W') m[c.name] = 'G'; draw(); } })), h('td', { class: 'c' }, mk('D'))));
      }
      body.append(h('div', { class: 'stable-wrap' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, ['Coluna', 'Conceder', 'Com Concessão', 'Negar'].map((t) => h('th', null, t)))), tb)));
    };
    pSel.onchange = draw;
    draw();
    showDialog({ title: `Permissões de Coluna - ${schema}.${name} (${g})`, width: 520, height: 440, content: h('div', { class: 'asec-form' }, field('Permissão:', pSel), body), buttons: [{ text: 'OK', primary: true }] });
  };
  const loadEffective = async (g) => {
    clear(effHost);
    const isRole = (await rowsOf(s, `SELECT type FROM ${qn(db)}.sys.database_principals WHERE name = ${qs(g)}`))[0]?.type === 'R';
    if (isRole) { effHost.append(h('div', { class: 'asec-note' }, 'As permissões efetivas só podem ser calculadas para usuários (EXECUTE AS USER não se aplica a funções).')); return; }
    const sel = perms.map((p) => `HAS_PERMS_BY_NAME(${qs(q2(schema, name))}, 'OBJECT', ${qs(p)}) AS ${qn(p)}`).join(', ');
    try {
      const r = await studio.exec(s, `EXECUTE AS USER = ${qs(g)}; SELECT ${sel}; REVERT;`, { db });
      const row = r.results?.[0]?.rows?.[0];
      if (!row) throw new Error('O servidor não devolveu as permissões efetivas.');
      const tb = h('tbody');
      perms.forEach((p, i) => tb.append(h('tr', null, h('td', null, p), h('td', { class: 'c' }, row[i] === '1' ? '✓' : row[i] === '0' ? '✗' : '?'))));
      effHost.append(h('div', { class: 'stable-wrap' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, h('th', null, 'Permissão'), h('th', null, 'Efetiva'))), tb)));
    } catch (e) {
      effHost.append(h('div', { class: 'asec-note' }, `Não foi possível calcular as permissões efetivas (mostrando só as explícitas): ${errText(e)}`));
    }
  };
  const show = (g) => {
    cur = g;
    const e = entry(g);
    clear(gridHost);
    if (!e.grid) e.grid = permissionGrid(perms, e.orig, e.grantors);
    const tabBtn = (id, t) => h('button', { class: 'btn' + (tab === id ? ' primary' : ''), type: 'button', onclick: () => { tab = id; show(g); } }, t);
    gridHost.append(h('div', { class: 'asec-sub-title' }, `Permissões para ${g}:`), h('div', { class: 'asec-btnrow' }, tabBtn('exp', 'Explícitas'), tabBtn('eff', 'Efetivas')));
    if (tab === 'exp') {
      gridHost.append(e.grid.el);
      if (columns.length) gridHost.append(h('div', { class: 'asec-btnrow' }, h('button', { class: 'btn', type: 'button', onclick: () => colsDialog(g) }, 'Permissões de Coluna...')));
    } else { gridHost.append(effHost); loadEffective(g); }
    drawList();
  };
  drawList();

  const content = h('div', { class: 'asec-sec' },
    h('div', null, h('div', { class: 'asec-sub-title' }, 'Usuários ou funções:'), list,
      h('div', { class: 'asec-btnrow' },
        h('button', { class: 'btn', type: 'button', onclick: async () => {
          const r = await selectDialog({ title: 'Selecionar Usuários ou Funções', load: () => listDbPrincipals(s, db), exclude: [...ents.keys()] });
          if (!r) return;
          for (const g of r) entry(g);
          show(r[r.length - 1]);
        } }, icon('add'), ' Pesquisar...'),
        h('button', { class: 'btn', type: 'button', title: 'Só remove da lista principais ainda sem permissões salvas; para retirar permissões existentes, desmarque-as.', onclick: () => {
          const e = cur && ents.get(cur);
          if (!e || Object.keys(e.orig).length || Object.keys(e.colOrig).length) return;
          ents.delete(cur); cur = null; clear(gridHost); drawList();
        } }, 'Remover da lista'))),
    gridHost);

  const collect = async () => {
    const plan = [];
    for (const [g, e] of ents) {
      if (e.grid) for (const q of S.permDiffSql(target, g, e.orig, e.grid.get())) plan.push(S.step(db, q));
      if (e.colCur) {
        for (const perm of S.COLUMN_PERMISSIONS) {
          const o = e.colOrig[perm] || {}, c = e.colCur[perm] || {};
          // um comando por coluna que mudou (mantém REVOKE/DENY/GRANT corretos por coluna)
          for (const col of new Set([...Object.keys(o), ...Object.keys(c)])) {
            for (const q of S.permDiffSql(target, g, { [perm]: o[col] }, { [perm]: c[col] }, [col])) plan.push(S.step(db, q));
          }
        }
      }
    }
    return { plan, folders: [{ db }] };
  };
  const icn = type === 'P' || ['FN', 'IF', 'TF'].includes(type) ? 'procedure' : type === 'V' ? 'view' : 'table';
  return adminDialog({ s, db, title: `Propriedades - ${schema}.${name} (Permissões)`, icon: icn, width: 760, height: 540, content, collect });
}
